//! FSM transition guards, live state/battery checks, online-suspend gating,
//! and last-ditch battery protection triggers.

use scootie_bus::field_text;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::fsm::*;
use crate::inhibitor;

use super::pump::{get_field, get_field_fresh, parse_bool, parse_charge, parse_nonneg};
use super::Service;

const LAST_DITCH_CBB_THRESHOLD: i32 = 50;
const LAST_DITCH_AUX_ENTER_MV: i32 = 11_500;
const LAST_DITCH_AUX_EXIT_MV: i32 = 11_700;

impl Service {
    // ------------------------------------------------------------------ guards

    fn target_from_ctx(&self, ev: &Event) -> String {
        match &ev.payload {
            Payload::Power { target, .. } => target.clone(),
            _ => self.transition.target.clone(),
        }
    }

    fn vehicle_from_ctx(&self, ev: &Event) -> String {
        match &ev.payload {
            Payload::Vehicle(s) => s.clone(),
            _ => self.transition.vehicle.clone(),
        }
    }

    pub(super) fn guard(&mut self, g: Guard, ev: &Event, bus: &mut dyn Bus) -> bool {
        match g {
            Guard::IsPowerCommandHigherPriority => self.higher_priority(&self.target_from_ctx(ev)),
            Guard::CanEnterLowPowerState => self.can_enter_low_power(ev, bus),
            Guard::CanAcceptExplicitHibernate => {
                match self.explicit_hibernate_state(&self.target_from_ctx(ev), bus) {
                    Ok(_) => true,
                    Err(reason) => {
                        // Guard side effect: publish the rejection while
                        // leaving the request id and target untouched because
                        // the transition action never runs.
                        self.log_warn(format!("Hibernation request rejected: {reason}"));
                        self.publish(
                            bus,
                            StateKey::PowerManager,
                            &[
                                (F_HIBERNATE_STATUS, "rejected"),
                                (F_HIBERNATE_ERROR, &reason),
                            ],
                        );
                        false
                    }
                }
            }
            Guard::HasNoBlockingInhibitors => !inhibitor::has_blocking_for(
                &self.inhibitors,
                &self.transition.target,
                self.battery_guard.automatic_last_ditch,
            ),
            Guard::HasOnlyModemInhibitors => {
                inhibitor::only_modem_blocking_for(
                    &self.inhibitors,
                    &self.transition.target,
                    self.battery_guard.automatic_last_ditch,
                ) && (!self.transition.modem_disabled || self.timeout.is_none())
            }
            Guard::CanProceedPastModemWait => {
                let last_ditch = self.battery_guard.automatic_last_ditch;
                !inhibitor::has_blocking_for(&self.inhibitors, &self.transition.target, last_ditch)
                    || inhibitor::only_modem_blocking_for(
                        &self.inhibitors,
                        &self.transition.target,
                        last_ditch,
                    )
            }
            Guard::IsVehicleNotInStandby => self.vehicle_from_ctx(ev) != VEHICLE_STANDBY,
            Guard::IsTargetSuspend => self.target_from_ctx(ev) == T_SUSPEND,
            Guard::IsTargetHibernate => matches!(
                self.target_from_ctx(ev).as_str(),
                "hibernate" | "hibernate-manual" | "hibernate-timer" | "hibernate-for" | "reboot"
            ),
            Guard::IsLastDitchTriggered => {
                self.refresh_last_ditch(bus);
                self.last_ditch_triggered()
            }
            Guard::IsLastDitchApplicableTarget => {
                matches!(self.transition.target.as_str(), "run" | "suspend")
            }
            Guard::IsAutomaticLastDitch => self.battery_guard.automatic_last_ditch,
        }
    }

    pub(super) fn higher_priority(&self, new_state: &str) -> bool {
        if new_state == T_RUN {
            return true;
        }
        match self.transition.target.as_str() {
            "hibernate-manual" | "hibernate-for" => !matches!(
                new_state,
                "hibernate" | "hibernate-timer" | "suspend" | "reboot"
            ),
            "hibernate" => !matches!(new_state, "hibernate-timer" | "suspend" | "reboot"),
            "reboot" => !matches!(new_state, "hibernate-timer" | "suspend"),
            "hibernate-timer" => !matches!(new_state, "suspend"),
            _ => true,
        }
    }

    fn can_enter_low_power(&mut self, ev: &Event, bus: &mut dyn Bus) -> bool {
        let target = self.target_from_ctx(ev);
        let vehicle = self.vehicle_from_ctx(ev);
        if target == T_RUN {
            return false;
        }
        if target == T_REBOOT {
            return vehicle == VEHICLE_STANDBY || vehicle == VEHICLE_SHUTTING_DOWN;
        }
        if vehicle != VEHICLE_STANDBY {
            return false;
        }
        if target == T_SUSPEND {
            if self.live_battery_present(bus) || self.live_battery_active(bus) {
                return false;
            }
            if self.suspend_blocked_while_online() {
                return false;
            }
        }
        true
    }

    pub(super) fn live_vehicle(&mut self, bus: &mut dyn Bus) -> String {
        get_field_fresh(bus, StateKey::Vehicle, F_STATE).unwrap_or_else(|| "unknown".into())
    }

    pub(super) fn live_battery_active(&mut self, bus: &mut dyn Bus) -> bool {
        [StateKey::Battery0, StateKey::Battery1].iter().any(|key| {
            let Ok(hash) = bus.state_get_fresh(*key) else {
                return true;
            };
            let state = hash.get(F_STATE).map(|v| v.to_string()).unwrap_or_default();
            if state == "active" {
                return true;
            }
            // NFC absence or a cached BMS word is not proof that a supply
            // stopped. Only the battery coordinator may publish this proof.
            !hash
                .get(F_POWER_CONFIRMED_OFF)
                .map(|v| v.to_string())
                .is_some_and(|v| v == "true")
        })
    }

    fn live_battery_present(&mut self, bus: &mut dyn Bus) -> bool {
        let p0 = get_field_fresh(bus, StateKey::Battery0, F_PRESENT)
            .map(|v| parse_bool(&v))
            .unwrap_or(self.battery_guard.b0_present);
        let p1 = get_field_fresh(bus, StateKey::Battery1, F_PRESENT)
            .map(|v| parse_bool(&v))
            .unwrap_or(self.battery_guard.b1_present);
        p0 || p1
    }

    pub(super) fn remote_connected(&self) -> bool {
        self.remote_access.is_connected()
    }

    fn suspend_blocked_while_online(&self) -> bool {
        if self.remote_access.suspend_when_online {
            return false;
        }
        if self.now_ms < self.remote_access.grace_until {
            return true;
        }
        self.remote_connected()
    }

    // --------------------------------------------------------------- last ditch

    pub(super) fn set_aux(&mut self, mv: i32) {
        if mv >= 0 {
            if self.battery_guard.aux_low_latched {
                if mv >= LAST_DITCH_AUX_EXIT_MV {
                    self.battery_guard.aux_low_latched = false;
                }
            } else if mv < LAST_DITCH_AUX_ENTER_MV {
                self.battery_guard.aux_low_latched = true;
            }
        }
    }

    pub(super) fn last_ditch_triggered(&mut self) -> bool {
        if !self.battery_guard.last_ditch_enabled {
            return false;
        }
        let slot0_missing = !self.battery_guard.b0_present || self.battery_guard.b0_charge == 0;
        let slot1_missing = !self.battery_guard.b1_present || self.battery_guard.b1_charge == 0;
        let both_missing = slot0_missing && slot1_missing;
        let cbb_low = self.battery_guard.cb_present
            && self.battery_guard.cb_charge >= 0
            && self.battery_guard.cb_charge < LAST_DITCH_CBB_THRESHOLD;
        if !(both_missing && (cbb_low || self.battery_guard.aux_low_latched)) {
            return false;
        }
        if self.now_ms < self.battery_guard.last_ditch_grace_until {
            return false;
        }
        true
    }

    pub(super) fn refresh_last_ditch(&mut self, bus: &mut dyn Bus) {
        if let Ok(h) = bus.state_get(StateKey::Battery0) {
            if let Some(v) = field_text(&h, F_PRESENT) {
                self.battery_guard.b0_present = parse_bool(&v);
            }
            if let Some(v) = field_text(&h, F_CHARGE) {
                self.battery_guard.b0_charge = parse_charge(&v);
            }
        }
        if let Ok(h) = bus.state_get(StateKey::Battery1) {
            if let Some(v) = field_text(&h, F_PRESENT) {
                self.battery_guard.b1_present = parse_bool(&v);
            }
            if let Some(v) = field_text(&h, F_CHARGE) {
                self.battery_guard.b1_charge = parse_charge(&v);
            }
        }
        if let Ok(h) = bus.state_get(StateKey::CbBattery) {
            if let Some(v) = field_text(&h, F_PRESENT) {
                self.battery_guard.cb_present = parse_bool(&v);
            }
            if let Some(v) = field_text(&h, F_CHARGE) {
                self.battery_guard.cb_charge = parse_charge(&v);
            }
        }
        if let Some(v) = get_field(bus, StateKey::AuxBattery, F_VOLTAGE) {
            self.set_aux(parse_nonneg(&v));
        }
    }

    pub(super) fn send_last_ditch_check(&mut self) {
        if self.last_ditch_triggered() && self.transition.vehicle_standby {
            self.enqueue(Event::power(EV_LAST_DITCH_CHECK, T_HIBERNATE, false, 0));
        } else if self.battery_guard.automatic_last_ditch
            && !self.last_ditch_triggered()
            && matches!(self.state, S_LOW_POWER_IMMINENT | S_WAITING_INHIBITORS)
        {
            self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
        }
    }

    pub(super) fn automatic_last_ditch_disabled(&self) -> bool {
        self.battery_guard.automatic_last_ditch && !self.battery_guard.last_ditch_enabled
    }
}
