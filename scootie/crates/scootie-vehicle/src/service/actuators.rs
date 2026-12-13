//! Actuators: seatbox/handlebar lock/unlock/verify/coast/safety-cut, power rails
//! (`set_power_ex`, `hardware_request`), horn rules, and ECU motion observation.

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::sys::boottime_ms;

use crate::bus::Bus;
use crate::consts::*;
use crate::device::VehicleHardware;

use super::{on_off, remove_inhibitors_by_who, Service, Usb0Gate};

/// Fault code mapping for digital outputs: only the rails a rider or mechanic
/// can act on are fault-reported.
fn output_fault_code(line: &str) -> Option<u8> {
    match line {
        OUT_ENGINE_POWER => Some(FAULT_ENGINE_POWER_OUTPUT),
        OUT_DASHBOARD_POWER => Some(FAULT_DASHBOARD_POWER_OUTPUT),
        OUT_ENGINE_BRAKE => Some(FAULT_ENGINE_BRAKE_OUTPUT),
        _ => None,
    }
}

impl Service {
    pub(super) fn write_output(
        &mut self,
        dev: &mut dyn VehicleHardware,
        line: &str,
        value: bool,
    ) -> bool {
        self.refresh_clock();
        // The invariant is at the common actuator boundary, including restore,
        // maintenance requests and every retry, rather than only FSM commands.
        if line == OUT_HANDLEBAR_LOCK_CLOSE && value && !self.steering_close_allowed(dev) {
            self.log_refusal(
                "handlebar:close refused (ride, motion unknown/moving, or unsafe physical position)",
            );
            return false;
        }
        let coil = [
            OUT_SEATBOX_LOCK,
            OUT_HANDLEBAR_LOCK_CLOSE,
            OUT_HANDLEBAR_LOCK_OPEN,
        ]
        .iter()
        .position(|candidate| *candidate == line);
        if value {
            if let Some(index) = coil {
                if !self.safety.pulse_permitted {
                    return false;
                }
                self.safety.pulse_permitted = false;
                self.safety.coil_maybe_high[index] = true;
            }
        }
        self.record_journal_fmt(|| format!("gpio:{line}={}", u8::from(value)));
        let value = if line == OUT_ENGINE_BRAKE && !dev.ready() {
            true
        } else {
            value
        };
        let ok = dev.write_output(line, value).is_ok();
        if coil.is_some() && ok && value {
            log::info!("actuator {line} pulse accepted");
        }
        if let Some(index) = coil {
            if ok {
                self.safety.coil_maybe_high[index] = value;
            }
        }
        if line == OUT_HANDLEBAR_LOCK_CLOSE && ok {
            self.safety.lock_close_active = value;
        }
        self.refresh_clock(); // dwell starts after the completed GPIO operation
        ok
    }

    /// Write a digital output and report/clear its fault code when applicable:
    /// a failed write to one of the three rider-relevant rails raises its fault
    /// code, and a successful write clears it. Other channels pass straight
    /// through.
    pub(super) fn write_output_faulted(
        &mut self,
        bus: &mut dyn Bus,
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
                    let _ = bus.fault_raise(FAULT_GROUP, &code.to_string());
                }
            }
        }
        ok
    }

    pub(super) fn resync_handlebar_latch(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // Sensor true = unlocked; the latch stores locked.
        let unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
        self.steering.unlocked = unlocked;
        self.set_handlebar_latch(bus, !unlocked);
    }

    // Acquire the suspend inhibitor and confirm via a fresh power-manager read
    // that the board is not entering sleep/hibernation/reboot before energizing
    // any 12 V solenoid. Fails closed: if either the inhibitor write or the PM
    // read fails, refuse the pulse so a solenoid can never remain energized
    // across a suspend.
    fn permit_pulse(&mut self, bus: &mut dyn Bus) -> Result<(), &'static str> {
        self.safety.pulse_permitted = false;
        self.safety.pulse_inhibit_owned = true; // even a failed call may have been applied/cached
        if let Err(err) = bus.set_add(SET_POWER_INHIBITS, "vehicle-actuator") {
            log::warn!(
                "power:inhibits: vehicle-actuator not acquired ({err}); refusing 12 V actuator pulse"
            );
            self.record_journal(
                "power:inhibits: vehicle-actuator not acquired (bus error); pulse refused",
            );
            return Err("inhibit-unavailable");
        }
        let state = match bus.state_get_fresh(StateKey::PowerManager) {
            Ok(pm) => field_text(&pm, "state").unwrap_or_default(),
            Err(err) => {
                log::warn!("power-manager state unreadable ({err}); refusing 12 V actuator pulse");
                self.record_journal("power-manager state unreadable; pulse refused");
                if bus
                    .set_remove(SET_POWER_INHIBITS, "vehicle-actuator")
                    .is_ok()
                {
                    self.safety.pulse_inhibit_owned = false;
                }
                return Err("pm-unreadable");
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
        if let Some(reason) = reason {
            log::warn!("actuator pulse refused: power-manager={reason}");
            if bus
                .set_remove(SET_POWER_INHIBITS, "vehicle-actuator")
                .is_ok()
            {
                self.safety.pulse_inhibit_owned = false;
            }
            return Err(reason);
        }
        self.safety.pulse_permitted = true;
        Ok(())
    }

    pub(super) fn reconcile_pulse_hold(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        for (i, line) in [
            OUT_SEATBOX_LOCK,
            OUT_HANDLEBAR_LOCK_CLOSE,
            OUT_HANDLEBAR_LOCK_OPEN,
        ]
        .iter()
        .enumerate()
        {
            let pulse_pending = if i == 0 {
                self.seatbox_pulse_off_at.is_some()
            } else {
                self.steering.coast_at.is_some()
            };
            if self.safety.coil_maybe_high[i] && !pulse_pending {
                self.write_output(dev, line, false);
            }
        }
        if self.safety.pulse_inhibit_owned && !self.safety.coil_maybe_high.iter().any(|high| *high)
        {
            self.safety.pulse_permitted = false;
            if bus
                .set_remove(SET_POWER_INHIBITS, "vehicle-actuator")
                .is_ok()
            {
                self.safety.pulse_inhibit_owned = false;
            }
        }
    }

    pub(super) fn open_seatbox(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if let Err(reason) = self.permit_pulse(bus) {
            // The rider pressed a physical button: say why nothing happens, in
            // the log and on the bus, instead of a silent no-op.
            self.log_refusal(&format!("seatbox pulse refused: power-manager={reason}"));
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
        self.record_journal("bus:topic:vehicle=seatbox:opened");
        let _ = bus.topic_publish(TOPIC_VEHICLE, b"seatbox:opened", TOPIC_MAX_LEN);
        self.write_output(dev, OUT_SEATBOX_LOCK, true);
        self.seatbox_pulse_off_at = Some(self.now + self.cfg.seatbox_pulse_ms);
    }

    /// Cancel any lock attempt, re-read the raw sensor, and — only if it still
    /// reads locked — start the unlock retry loop.
    pub(super) fn unlock_handlebar_if_needed(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.cancel_handlebar_lock();
        self.steering.unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
        if !self.steering.unlocked {
            self.unlock_handlebar(bus, dev);
        }
    }

    /// Pulse the handlebar lock solenoid: drive the active side high with the
    /// complementary side low, dwell, then coast both low.
    pub(super) fn pulse_handlebar_lock(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        lock: bool,
    ) -> bool {
        self.refresh_clock();
        if lock && !self.steering_close_allowed(dev) {
            self.log_refusal("handlebar:lock refused (no fresh stopped proof or unsafe state)");
            return false;
        }
        if let Err(reason) = self.permit_pulse(bus) {
            self.log_refusal(&format!("steering pulse refused: power-manager={reason}"));
            return false;
        }
        // Complementary coil goes low before energizing the requested side.
        if !self.write_output(
            dev,
            if lock {
                OUT_HANDLEBAR_LOCK_OPEN
            } else {
                OUT_HANDLEBAR_LOCK_CLOSE
            },
            false,
        ) {
            self.safety.pulse_permitted = false;
            return false;
        }
        let ok = self.write_output(
            dev,
            if lock {
                OUT_HANDLEBAR_LOCK_CLOSE
            } else {
                OUT_HANDLEBAR_LOCK_OPEN
            },
            true,
        );
        self.steering.coast_at = Some(self.now + self.cfg.handlebar_lock_pulse_ms);
        ok
    }

    pub(super) fn steering_close_allowed(&mut self, dev: &mut dyn VehicleHardware) -> bool {
        let motion_now = if self.realtime {
            boottime_ms()
        } else {
            self.now
        };
        !matches!(
            self.state,
            VehicleState::ReadyToDrive
                | VehicleState::HibernationInitialHold
                | VehicleState::HibernationAwaitingConfirm
                | VehicleState::HibernationSeatbox
                | VehicleState::HibernationConfirm
        ) && self.safety.motion_sample.is_some_and(|(sample, stopped)| {
            stopped && sample <= motion_now && motion_now - sample <= 500
        }) && dev.read_input(IN_KICKSTAND) == Ok(true)
            && dev.read_input(IN_HANDLEBAR_POSITION) == Ok(true)
    }

    pub(super) fn cancel_unsafe_close(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
        if self.steering.lock_window_at.is_some() && self.state != VehicleState::ReadyToDrive {
            self.steering.lock_verify_at = Some(self.now + 100);
        } else {
            self.cancel_handlebar_lock();
        }
        let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string());
        self.log_refusal("handlebar:close cancelled (stopped proof lost)");
    }

    pub(super) fn finish_engine_poweroff(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        if self.safety.pending_engine_poweroff
            && self.steering.lock_window_at.is_none()
            && self.steering.lock_verify_at.is_none()
            && self.steering.coast_at.is_none()
        {
            self.safety.pending_engine_poweroff = false;
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
        }
    }

    pub(super) fn observe_motion(&mut self, bus: &mut dyn Bus) {
        let Ok(h) = bus.state_get(StateKey::EngineEcu) else {
            self.safety.motion_sample = None;
            return;
        };
        let source = field_text(&h, "motion:source").filter(|s| !s.is_empty());
        let sequence = field_text(&h, "motion:sequence").and_then(|v| v.parse::<u64>().ok());
        let sample =
            field_text(&h, "motion:sample-boottime-ms").and_then(|v| v.parse::<u64>().ok());
        let stopped = field_text(&h, "motion:stopped").as_deref() == Some("true");
        let (Some(source), Some(sequence), Some(sample)) = (source, sequence, sample) else {
            self.safety.motion_sample = None;
            return;
        };
        if Some(source.as_str()) != self.safety.motion_source.as_deref() {
            self.safety.motion_source = Some(source);
            self.safety.motion_sequence = sequence;
            self.safety.motion_sample = None; // first observation after restart is not continuity proof
            return;
        }
        if sequence < self.safety.motion_sequence {
            self.safety.motion_sample = None;
            return;
        }
        if sequence == self.safety.motion_sequence && self.safety.motion_sample.is_none() {
            return;
        }
        self.safety.motion_sequence = sequence;
        self.safety.motion_sample = Some((sample, stopped));
    }

    /// Drop any active handlebar positioning window and pending lock
    /// verification.
    pub(super) fn cancel_handlebar_lock(&mut self) {
        self.steering.lock_window_at = None;
        self.steering.lock_verify_at = None;
        self.steering.lock_attempts = 0;
    }

    /// Cancel any pending handlebar unlock verification and retry counter.
    pub(super) fn cancel_handlebar_unlock(&mut self) {
        self.steering.unlock_at = None;
        self.steering.unlock_attempts = 0;
    }

    /// Lock the handlebar immediately when the bars are in the detent,
    /// otherwise arm the 60 s positioning window and lock when
    /// `handlebar_position` reports arrival.
    pub(super) fn lock_handlebar(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.cancel_handlebar_lock();
        if self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) == Some(false) {
            return;
        }
        self.steering.lock_window_at = Some(self.now + T_HANDLEBAR_LOCK_WINDOW);
        match self.read_opt(dev, IN_HANDLEBAR_POSITION) {
            Some(true) => self.lock_handlebar_attempt(bus, dev),
            Some(false) => {
                self.log_info("handlebar:lock window armed (bars out of position)");
                self.steering.lock_window_at = Some(self.now + T_HANDLEBAR_LOCK_WINDOW);
            }
            None => self.log_refusal("handlebar:lock skipped (position read failed)"),
        }
    }

    /// Execute one handlebar lock attempt: pulse, then schedule sensor
    /// verification after [`T_HANDLEBAR_RETRY_DELAY`].
    pub(super) fn lock_handlebar_attempt(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.refresh_clock();
        if !self.steering_close_allowed(dev) {
            // Await fresh proof without spending an actuator attempt. The
            // initial positioning deadline still bounds this wait.
            self.steering.lock_verify_at = Some(self.now + 100);
            return;
        }
        self.steering.lock_attempts += 1;
        let attempts = self.steering.lock_attempts;
        self.log_info(&format!(
            "handlebar:lock attempt {attempts}/{HANDLEBAR_LOCK_RETRIES}"
        ));
        self.pulse_handlebar_lock(bus, dev, true);
        self.steering.lock_verify_at =
            Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_RETRY_DELAY);
    }

    /// Verify the handlebar lock sensor after a lock pulse and retry or fault.
    pub(super) fn verify_handlebar_lock(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        let Some(unlocked) = self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) else {
            self.log_refusal("handlebar:lock verify skipped (sensor read failed)");
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string());
            self.cancel_handlebar_lock();
            return;
        };
        self.steering.unlocked = unlocked;
        if !unlocked {
            self.log_info("handlebar:locked (sensor confirmed)");
            let _ = bus.fault_clear(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string());
            self.set_handlebar_latch(bus, true);
            if self.state == VehicleState::HopOn || self.state == VehicleState::HopOnLearning {
                self.steering.hop_on_lock_owned = true;
            }
            self.cancel_handlebar_lock();
        } else if self.steering.lock_attempts < HANDLEBAR_LOCK_RETRIES {
            self.lock_handlebar_attempt(bus, dev);
        } else {
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string());
            self.log_refusal("handlebar:lock failed (sensor still unlocked)");
            self.cancel_handlebar_lock();
        }
    }

    /// Unlock the handlebar: pulse, verify after the settle delay, and retry up
    /// to [`HANDLEBAR_UNLOCK_MAX_ATTEMPTS`] total attempts before raising
    /// [`FAULT_STEERING_UNLOCK_FAILED`] and cancelling verification.
    pub(super) fn unlock_handlebar(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.cancel_handlebar_unlock();
        self.log_info("handlebar:unlock");
        self.steering.unlock_attempts = 1;
        self.pulse_handlebar_lock(bus, dev, false);
        self.steering.unlock_at =
            Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_UNLOCK_DELAY);
    }

    pub(super) fn verify_handlebar_unlock(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        let Some(unlocked) = self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) else {
            self.log_refusal("handlebar:unlock verify skipped (sensor read failed)");
            self.cancel_handlebar_unlock();
            return;
        };
        self.steering.unlocked = unlocked;
        if unlocked {
            self.log_info("handlebar:unlocked (sensor confirmed)");
            let _ = bus.fault_clear(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string());
            self.set_handlebar_latch(bus, false);
            self.cancel_handlebar_unlock();
            return;
        }
        if !matches!(
            self.state,
            VehicleState::Parked | VehicleState::ReadyToDrive
        ) {
            self.log_info("handlebar:unlock stopped (state changed)");
            self.cancel_handlebar_unlock();
            return;
        }
        if self.steering.unlock_attempts >= HANDLEBAR_UNLOCK_MAX_ATTEMPTS {
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string());
            self.log_refusal("handlebar:unlock failed (sensor still locked)");
            self.cancel_handlebar_unlock();
            return;
        }
        let delay = if self.steering.unlock_attempts <= HANDLEBAR_UNLOCK_RETRIES {
            T_HANDLEBAR_UNLOCK_DELAY
        } else {
            (u64::from(self.steering.unlock_attempts - HANDLEBAR_UNLOCK_RETRIES) * 1_000).min(5_000)
        };
        self.steering.unlock_attempts += 1;
        let attempts = self.steering.unlock_attempts;
        self.log_info(&format!(
            "handlebar:unlock retry {attempts}/{HANDLEBAR_UNLOCK_MAX_ATTEMPTS} in {delay} ms"
        ));
        self.pulse_handlebar_lock(bus, dev, false);
        self.steering.unlock_at = Some(self.now + self.cfg.handlebar_lock_pulse_ms + delay);
    }

    /// Publish the latched (commanded/confirmed) handlebar lock state.
    pub(super) fn set_handlebar_latch(&mut self, bus: &mut dyn Bus, locked: bool) {
        self.steering.latched_locked = locked;
        self.record_journal_fmt(|| {
            format!(
                "bus:vehicle.handlebar.lock-state={}",
                if locked { "locked" } else { "unlocked" }
            )
        });
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "handlebar:lock-state".into(),
                Val::Text(if locked { "locked" } else { "unlocked" }.into()),
            )],
        );
    }

    /// Check whether the horn is enabled under the current `scooter.enable-horn`
    /// mode.
    pub(super) fn horn_allowed(&self) -> bool {
        match self.settings.horn_enable_mode.as_str() {
            "false" => false,
            "in-drive" => self.state == VehicleState::ReadyToDrive,
            _ => true,
        }
    }

    /// Check whether an open seatbox lid mutes the manual horn while unlocked.
    pub(super) fn seatbox_blocks_horn(&mut self, dev: &mut dyn VehicleHardware) -> bool {
        if self.settings.horn_when_seatbox_open || self.read(dev, IN_SEATBOX_LOCK_SENSOR) {
            return false;
        }
        self.state != VehicleState::Standby
    }

    /// `scooter.handlebar-unlocked` (service mode): release the latch and
    /// suppress auto re-lock; clearing it re-locks only in stand-by.
    pub(super) fn apply_handlebar_override(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        unlock: bool,
    ) {
        self.settings.handlebar_unlocked_override = unlock;
        if unlock {
            self.log_info("service-mode: handlebar stays unlocked");
            self.cancel_handlebar_lock();
            self.pulse_handlebar_lock(bus, dev, false);
            self.set_handlebar_latch(bus, false);
        } else if self.state == VehicleState::Standby {
            self.log_info("service-mode off: re-locking in stand-by");
            self.lock_handlebar(bus, dev);
        }
    }

    pub(super) fn set_power(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        component: &str,
        enabled: bool,
    ) -> bool {
        self.set_power_ex(bus, dev, component, enabled, false)
    }

    /// Drive a power rail, with an optional `force` override
    /// (`dashboard:off:force`) that bypasses the in-progress-update guard.
    pub(super) fn set_power_ex(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        component: &str,
        enabled: bool,
        force: bool,
    ) -> bool {
        // An update in progress holds the dashboard rail for both shutdown and
        // manual `dashboard:off`; only `:force` overrides it.
        if component == OUT_DASHBOARD_POWER && !enabled && !force && self.dbc_ota.updating {
            self.record_journal("bus:dashboard-power=held (update in progress)");
            return true;
        }

        if component == OUT_DASHBOARD_POWER && !enabled && self.dashboard_ready {
            // The dashboard cannot clear its own flag before losing power.
            self.dashboard_ready = false;
            self.record_journal("bus:dashboard.ready=false");
            let _ = bus.state_push(StateKey::Dashboard, &[("ready".into(), Val::Bool(false))]);
        }

        // Drive the GPIO line before any bus state reflects the new rail level.
        let ok = self.write_output_faulted(bus, dev, component, enabled);

        // Cutting the dashboard rail is the only reliable place to release the
        // DBC's transfer inhibitor: its owner dies with this cut and its deferred
        // removal never runs.
        if component == OUT_DASHBOARD_POWER && !enabled {
            self.record_journal_fmt(|| {
                format!("bus:set:{SET_POWER_INHIBITS} remove download-transfer:dbc")
            });
            remove_inhibitors_by_who(bus, "download-transfer:dbc");
        }

        if component == OUT_DASHBOARD_POWER {
            let wire = on_off(enabled);
            self.record_journal_fmt(|| format!("bus:vehicle.dashboard:power={wire}"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("dashboard:power".into(), Val::Text(wire.into()))],
            );
            // Publish dashboard power on `system` so the PPP link manager can
            // slave the link to the dashboard rail.
            self.record_journal_fmt(|| format!("bus:system.dashboard-power={wire}"));
            let _ = bus.state_push(
                StateKey::System,
                &[("dashboard-power".into(), Val::Text(wire.into()))],
            );

            // An open gate keeps usb0 up regardless of dashboard power.
            if self.usb0_gate_state() == Usb0Gate::Open {
                self.record_journal("usb0:link=up (gate open)");
                let _ = dev.set_usb0(true);
            } else {
                self.record_journal_fmt(|| {
                    format!("usb0:link={}", if enabled { "up" } else { "down" })
                });
                let _ = dev.set_usb0(enabled);
            }
            self.record_usb0_gate(bus, self.usb0_gate_state());
        }

        if component == OUT_ENGINE_POWER {
            let wire = on_off(enabled);
            self.record_journal_fmt(|| format!("bus:vehicle.engine-power={wire}"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("engine-power".into(), Val::Text(wire.into()))],
            );
            // The controller is powered again, so the brake-ordering interlock
            // no longer holds it dark — the only condition that resolves
            // fault 7.
            if enabled {
                let _ = bus.fault_clear(FAULT_GROUP, &FAULT_ECU_HELD_UNPOWERED.to_string());
            }
        }
        ok
    }

    /// Handle a `scooter:hardware` command (`component:action[:force]`).
    /// `force` only changes `dashboard:off`: it overrides the
    /// in-progress-update refusal and skips the clean `dbc:command poweroff`
    /// plus its grace window.
    pub(super) fn hardware_request(
        &mut self,
        payload: &str,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        let mut parts = payload.split(':');
        let (Some(component), Some(action), third) = (parts.next(), parts.next(), parts.next())
        else {
            self.record_journal_fmt(|| format!("hardware:invalid command format {payload:?}"));
            return;
        };
        if parts.next().is_some() {
            self.record_journal_fmt(|| format!("hardware:invalid command format {payload:?}"));
            return;
        }
        let force = third == Some("force");
        match (component, action) {
            ("dashboard", "on") => {
                self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
            }
            ("dashboard", "off") => {
                if !force && self.dbc_ota.updating {
                    self.record_journal(
                        "hardware:dashboard:off refused (DBC update in progress; use :force)",
                    );
                    return;
                }
                if !force {
                    // Ask the DBC to halt cleanly and give it the grace window
                    // before cutting the rail; `:force` skips both.
                    self.record_journal("queue:dbc:command=poweroff");
                    let _ = bus.queue_send(Q_DBC_COMMAND, b"poweroff");
                    let at = self.now + T_DBC_POWEROFF_GRACE;
                    self.dbc_ota.dashboard_cut_at = Some(at);
                    self.record_journal_fmt(|| format!("timer:dashboard-cut={at}"));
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
                if self.steering_close_allowed(dev) {
                    self.lock_handlebar(bus, dev);
                } else {
                    self.record_journal("hardware:handlebar lock refused (unsafe state or motion)");
                }
            }
            ("handlebar", "unlock") => {
                self.pulse_handlebar_lock(bus, dev, false);
            }
            _ => {}
        }
    }

    pub(super) fn maintain_hardware(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.refresh_clock();
        if self.safety.lock_close_active && !self.steering_close_allowed(dev) {
            self.cancel_unsafe_close(bus, dev);
        }
        let ready = dev.ready();
        if self.safety.hardware_ready != Some(ready) {
            self.safety.hardware_ready = Some(ready);
            if ready {
                log::info!("mandatory vehicle hardware ready");
            } else {
                log::error!("mandatory vehicle hardware unavailable; propulsion inhibited");
            }
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("hardware:ready".into(), Val::Bool(ready))],
            );
            if !ready {
                self.write_output(dev, OUT_ENGINE_BRAKE, true);
                let _ = bus.fault_raise(FAULT_GROUP, "9");
            } else {
                let _ = bus.fault_clear(FAULT_GROUP, "9");
            }
        }
        self.reconcile_pulse_hold(bus, dev);
        self.finish_engine_poweroff(bus, dev);
    }
}
