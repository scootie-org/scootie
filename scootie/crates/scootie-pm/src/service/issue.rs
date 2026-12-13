//! Low-power state entry, quiesce and wake-timer handshakes, RTC wakealarm
//! programming, explicit hibernate preparation, and platform power issue.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::device::{PmDevice, PowerCmd};
use crate::fsm::*;
use crate::inhibitor;

use super::pump::get_field;
use super::Service;

/// How long PM waits for `scootie-bluetooth` to confirm the nRF was told to
/// quiesce.
const QUIESCE_TIMEOUT_MS: u64 = 3_000;
/// Short settle time after quiesce confirmation before issuing suspend.
const QUIESCE_MARGIN_MS: u64 = 200;
/// How long a parked vehicle may take to reach stand-by for an explicit
/// hibernate request.
// Vehicle can retain ECU power through its 60 s steering-position window.
// Include the normal 5 s shutdown dwell and 5 s scheduling/transport margin.
const HIBERNATE_PREP_TIMEOUT_MS: u64 = 70_000;

fn is_hibernate_target(target: &str) -> bool {
    matches!(
        target,
        T_HIBERNATE | T_HIBERNATE_MANUAL | T_HIBERNATE_TIMER | T_HIBERNATE_FOR
    )
}

impl Service {
    // ------------------------------------------------------------- enter/exit

    pub(super) fn enter(&mut self, state: StateId, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        match on_enter(state) {
            Enter::None => {}
            Enter::LowPowerImminent => {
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
                if self.transition.target == T_HIBERNATE_FOR
                    && self.wake_timer.hibernate_for_wake_seconds > 0
                {
                    self.wake_timer.armed = false;
                    self.wake_timer.ack_seconds = None;
                    self.wake_timer.ack_armed_flag = false;
                    let val = self.wake_timer.hibernate_for_wake_seconds.to_string();
                    // Clear stale ACK fields on the bus before announcing the
                    // new duration so a previous cycle's "true" cannot falsely
                    // ACK this hibernate-for round (H2).
                    self.publish(
                        bus,
                        StateKey::PowerManager,
                        &[
                            (F_WAKE_TIMER_ARMED, ""),
                            (F_WAKE_TIMER_ACK_SECONDS, ""),
                            (F_WAKE_TIMER_SECONDS, &val),
                        ],
                    );
                    self.log_info(format!("wake-timer-seconds={val}"));
                }
            }
            Enter::WaitingInhibitors => {
                self.transition.modem_wait_timed_out = false;
                self.log_info("waiting-inhibitors");
                if !self.transition.hibernate_request_id.is_empty() {
                    self.publish(
                        bus,
                        StateKey::PowerManager,
                        &[
                            (F_HIBERNATE_STATUS, "waiting-inhibitors"),
                            (F_HIBERNATE_ERROR, ""),
                        ],
                    );
                }
                let last_ditch = self.battery_guard.automatic_last_ditch;
                if !inhibitor::has_blocking_for(
                    &self.inhibitors,
                    &self.transition.target,
                    last_ditch,
                ) {
                    self.enqueue(Event::new(EV_INHIBITORS_CHANGED));
                } else if inhibitor::only_modem_blocking_for(
                    &self.inhibitors,
                    &self.transition.target,
                    last_ditch,
                ) {
                    self.resend_disable_modem(bus);
                }
            }
            Enter::IssuingLowPower => {
                self.log_info("issuing-low-power");
                self.begin_issue(bus, dev);
            }
        }
    }

    pub(super) fn begin_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        if self.automatic_last_ditch_disabled()
            || (self.battery_guard.automatic_last_ditch && !self.last_ditch_triggered())
        {
            self.published_state = Some(map_power_state(&self.transition.target));
            self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
            return;
        }
        if self.transition.target == T_SUSPEND {
            // The event loop may have been blocked, so the cached vehicle state
            // can be stale: re-read ground truth before announcing anything.
            if self.live_vehicle(bus) != VEHICLE_STANDBY {
                self.log_warn("Aborting suspend before announce: vehicle no longer in stand-by");
                // `notify_state` runs after `enter` returns and would publish the
                // `suspending` label this state maps to. Announce only after
                // passing this gate by pre-marking the label as published (the
                // abort's transition to `running` resets it).
                self.published_state = Some(map_power_state(&self.transition.target));
                self.abort_low_power(bus, "vehicle left stand-by");
                return;
            }
            // Make the ack a fresh transition: the producer never clears the
            // field and the broker only publishes value changes, so a second
            // round would otherwise observe the previous round's ack.
            let label = map_power_state(&self.transition.target);
            let _ = bus.state_push(
                StateKey::PowerManager,
                &[(F_POWER_STATE_SENT.to_string(), Val::Text(String::new()))],
            );
            self.quiesce.expected = label.clone();
            self.quiesce.acked = false;
            self.set_state(&label, false, bus);
            self.quiesce.awaiting = true;
            self.quiesce.deadline = self.now_ms + QUIESCE_TIMEOUT_MS;
            self.quiesce.margin_until = None;
            return;
        }
        if self.transition.target == T_HIBERNATE_FOR
            && self.wake_timer.hibernate_for_wake_seconds > 0
            && !self.wake_timer.armed
        {
            if self.wake_timer.ack_valid() {
                self.wake_timer.armed = true;
            } else {
                self.publish(
                    bus,
                    StateKey::PowerManager,
                    &[
                        (F_HIBERNATE_STATUS, "waiting-wake-timer"),
                        (F_HIBERNATE_ERROR, ""),
                    ],
                );
                self.wake_timer.awaiting = true;
                self.wake_timer.deadline = self.now_ms + self.wake_timer_ack_timeout();
                return;
            }
        }
        if is_hibernate_target(&self.transition.target) {
            self.start_hibernate_quiesce(bus);
            return;
        }
        self.commit_issue(bus, dev);
    }

    /// Verify all hibernation abort gates before announcing `hibernating*`
    /// (which arms the nRF's hardware power-cut countdown) or issuing poweroff.
    fn verify_hibernate_preconditions(&mut self, bus: &mut dyn Bus) -> bool {
        if self.automatic_last_ditch_disabled()
            || (self.battery_guard.automatic_last_ditch && !self.last_ditch_triggered())
        {
            self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
            return false;
        }
        if let Err(error) = self.confirm_wake_profile(bus) {
            self.abort_low_power(bus, &format!("wake profile not ready: {error}"));
            return false;
        }
        self.inhibitors = match bus.set_all_fresh(SET_POWER_INHIBITS) {
            Ok(members) => inhibitor::decode(&members),
            Err(_) => {
                self.abort_low_power(bus, "cannot confirm power inhibitors");
                return false;
            }
        };
        let last_ditch = self.battery_guard.automatic_last_ditch;
        let blocked = if self.transition.modem_wait_timed_out {
            inhibitor::has_non_modem_blocking_for(
                &self.inhibitors,
                &self.transition.target,
                last_ditch,
            )
        } else {
            inhibitor::has_blocking_for(&self.inhibitors, &self.transition.target, last_ditch)
        };
        if blocked {
            self.log_warn("late blocking inhibitor; back to waiting-inhibitors");
            self.enqueue(Event::new(EV_LATE_BLOCKING_INHIBITOR));
            return false;
        }
        if self.live_vehicle(bus) != VEHICLE_STANDBY {
            self.abort_low_power(bus, "vehicle no longer in a safe power-transition state");
            return false;
        }
        true
    }

    /// Publish `power-manager:state = "<hibernating*>"` and wait up to
    /// `QUIESCE_TIMEOUT_MS` for `scootie-bluetooth` to acknowledge
    /// `power-state-sent = "<hibernating*>"` before invoking `/sbin/poweroff`.
    fn start_hibernate_quiesce(&mut self, bus: &mut dyn Bus) {
        if !self.verify_hibernate_preconditions(bus) {
            self.published_state = Some(map_power_state(&self.transition.target));
            return;
        }
        let label = map_power_state(&self.transition.target);
        let _ = bus.state_push(
            StateKey::PowerManager,
            &[(F_POWER_STATE_SENT.to_string(), Val::Text(String::new()))],
        );
        self.quiesce.expected = label.clone();
        self.quiesce.acked = false;
        self.set_state(&label, false, bus);
        self.quiesce.awaiting = true;
        self.quiesce.deadline = self.now_ms + QUIESCE_TIMEOUT_MS;
        self.quiesce.margin_until = None;
    }

    fn issue_poweroff(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        self.wake_timer.awaiting = false;
        if !self.transition.hibernate_request_id.is_empty() {
            self.publish(
                bus,
                StateKey::PowerManager,
                &[(F_HIBERNATE_STATUS, "powering-off")],
            );
        }
        self.log_info("issue:poweroff");
        if let Err(e) = dev.power(PowerCmd::PowerOff) {
            self.log_warn(format!("poweroff failed: {e}"));
            self.clear_hibernate_request("failed", "the platform poweroff call failed", bus);
            self.abort_low_power(bus, "the platform poweroff call failed");
        }
    }

    pub(super) fn resolve_pending_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        if self.quiesce.awaiting {
            if self.state != S_ISSUING_LOW_POWER {
                // An event (e.g. `run`) took the FSM out of the issue state.
                self.quiesce.clear();
                return;
            }
            if is_hibernate_target(&self.transition.target) {
                if self.quiesce.acked {
                    self.quiesce.awaiting = false;
                    self.quiesce.expected.clear();
                    self.issue_poweroff(bus, dev);
                } else if self.now_ms >= self.quiesce.deadline {
                    self.quiesce.awaiting = false;
                    let expected = std::mem::take(&mut self.quiesce.expected);
                    self.log_warn(format!(
                        "hibernate quiesce ACK timeout ({expected}); proceeding with poweroff"
                    ));
                    self.issue_poweroff(bus, dev);
                }
                return;
            }
            if let Some(margin) = self.quiesce.margin_until {
                if self.now_ms >= margin {
                    self.quiesce.clear();
                    // Re-check live vehicle and battery ground truth after the
                    // quiesce settle margin before suspending.
                    if self.live_vehicle(bus) != VEHICLE_STANDBY {
                        self.abort_low_power(bus, "vehicle left stand-by");
                    } else if self.live_battery_active(bus) {
                        self.abort_low_power(bus, "a battery is active");
                    } else {
                        self.commit_issue(bus, dev);
                    }
                }
                return;
            }
            if self.quiesce.acked {
                self.quiesce.margin_until = Some(self.now_ms + QUIESCE_MARGIN_MS);
                return;
            }
            if self.now_ms >= self.quiesce.deadline {
                self.quiesce.awaiting = false;
                self.quiesce.expected.clear();
                self.log_warn("no confirmation that the nRF was told; aborting suspend to avoid the wake loop");
                self.enable_modem(bus);
                self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
            }
            return;
        }
        if self.state != S_ISSUING_LOW_POWER || !self.wake_timer.awaiting {
            return;
        }
        if self.wake_timer.ack_valid() {
            self.wake_timer.awaiting = false;
            self.wake_timer.armed = true;
            self.start_hibernate_quiesce(bus);
        } else if self.now_ms >= self.wake_timer.deadline {
            self.wake_timer.awaiting = false;
            self.log_warn("wake-timer ACK timeout; aborting");
            self.clear_hibernate_request("failed", "wake timer acknowledgement timed out", bus);
            self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
        }
    }

    /// A positive RPC proves the wake profile is in the hardware for this
    /// attempt. Merely finding no alarm inhibitor is insufficient: alarm's
    /// watcher may not have observed the imminent state yet.
    fn confirm_wake_profile(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        if self.transition.target == T_REBOOT || self.battery_guard.automatic_last_ditch {
            return Ok(());
        }
        let settings = bus.state_get_fresh(StateKey::Settings)?;
        let enabled = |key: &str| -> Result<bool, String> {
            match settings.get(key).map(|v| v.to_string()).as_deref() {
                Some("true") => Ok(true),
                Some("false") => Ok(false),
                _ => Err(format!("cannot confirm {key}")),
            }
        };
        if !enabled("alarm.enabled")? || !enabled("alarm.trigger.motion")? {
            return Ok(());
        }
        let reply = bus.rpc_call(
            "motion.prepare-hibernation",
            br#"{"profile":"armed-hibernation"}"#,
            1_500,
        )?;
        let reply: serde_json::Value = serde_json::from_slice(&reply)
            .map_err(|e| format!("invalid wake profile reply: {e}"))?;
        if reply.get("programmed").and_then(|v| v.as_bool()) == Some(true)
            && reply.get("profile").and_then(|v| v.as_str()) == Some("armed-hibernation")
        {
            Ok(())
        } else {
            Err("motion wake profile was not confirmed".into())
        }
    }

    pub(super) fn commit_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        self.wake_timer.awaiting = false;
        if let Err(error) = self.confirm_wake_profile(bus) {
            self.abort_low_power(bus, &format!("wake profile not ready: {error}"));
            return;
        }
        // Recheck at the actual syscall boundary; cached state may precede a
        // broker failure or a newly acquired battery/update inhibitor.
        self.inhibitors = match bus.set_all_fresh(SET_POWER_INHIBITS) {
            Ok(members) => inhibitor::decode(&members),
            Err(_) => {
                self.abort_low_power(bus, "cannot confirm power inhibitors");
                return;
            }
        };
        let last_ditch = self.battery_guard.automatic_last_ditch;
        let blocked = if self.transition.modem_wait_timed_out {
            inhibitor::has_non_modem_blocking_for(
                &self.inhibitors,
                &self.transition.target,
                last_ditch,
            )
        } else {
            inhibitor::has_blocking_for(&self.inhibitors, &self.transition.target, last_ditch)
        };
        if blocked {
            self.log_warn("late blocking inhibitor; back to waiting-inhibitors");
            self.enqueue(Event::new(EV_LATE_BLOCKING_INHIBITOR));
            return;
        }
        if !self.transition.hibernate_request_id.is_empty() {
            self.publish(
                bus,
                StateKey::PowerManager,
                &[(F_HIBERNATE_STATUS, "powering-off")],
            );
        }
        // Every target rechecks vehicle ground truth after preparation, ACKs
        // and inhibitor waits. A cached parked/stand-by state must never allow
        // a later poweroff or reboot during a ride. Reboot allows an orderly
        // `shutting-down` state; hibernate and suspend require `stand-by`.
        let vehicle = self.live_vehicle(bus);
        let safe_vehicle = if self.transition.target == T_REBOOT {
            vehicle == VEHICLE_STANDBY || vehicle == VEHICLE_SHUTTING_DOWN
        } else {
            vehicle == VEHICLE_STANDBY
        };
        if !safe_vehicle {
            self.abort_low_power(bus, "vehicle no longer in a safe power-transition state");
            return;
        }
        match self.transition.target.as_str() {
            T_SUSPEND => {
                if self.live_battery_active(bus) {
                    self.abort_low_power(bus, "a battery is active");
                    return;
                }
                self.program_rtc_wakealarm_for_suspend(dev);
                log::info!(
                    "suspend requested; wake profile, inhibitors and battery OFF proof verified"
                );
                match dev.power(PowerCmd::Suspend) {
                    Ok(Some(irq)) => self.handle_wakeup_after_suspend(&irq, bus),
                    Ok(None) => self.abort_low_power(bus, "suspend returned without a wake source"),
                    Err(e) => self.abort_low_power(bus, &format!("suspend failed: {e}")),
                }
            }
            T_HIBERNATE | T_HIBERNATE_MANUAL | T_HIBERNATE_TIMER | T_HIBERNATE_FOR => {
                if self.automatic_last_ditch_disabled()
                    || (self.battery_guard.automatic_last_ditch && !self.last_ditch_triggered())
                {
                    self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
                    return;
                }
                self.issue_poweroff(bus, dev);
            }
            T_REBOOT => {
                self.log_info("issue:reboot");
                if let Err(e) = dev.power(PowerCmd::Reboot) {
                    self.log_warn(format!("reboot failed: {e}"));
                    self.abort_low_power(bus, "the platform reboot call failed");
                }
            }
            _ => {}
        }
    }

    fn next_rtc_wakealarm_delta_secs(&self) -> Option<u64> {
        let timer_rem_ms = self.timer.due().map(|due| due.saturating_sub(self.now_ms));
        let cron_rem_ms = (self.wall_ms > 0)
            .then(|| self.sched.next_fire_wall_ms())
            .flatten()
            .and_then(|t| u64::try_from(t.checked_sub(self.wall_ms)?).ok())
            .filter(|&rem| rem > 0);
        let earliest_ms = match (timer_rem_ms, cron_rem_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }?;
        Some((earliest_ms.saturating_add(999) / 1_000).max(1))
    }

    fn program_rtc_wakealarm_for_suspend(&mut self, dev: &mut dyn PmDevice) {
        if let Some(delta_secs) = self.next_rtc_wakealarm_delta_secs() {
            match dev.set_rtc_wakealarm(Some(delta_secs)) {
                Ok(()) => {
                    self.transition.rtc_wakealarm_armed = true;
                    log::info!("rtc wakealarm armed for +{delta_secs}s");
                }
                Err(e) => self.log_warn(format!("rtc wakealarm failed: {e}")),
            }
        } else if self.transition.rtc_wakealarm_armed {
            if let Err(e) = dev.set_rtc_wakealarm(None) {
                self.log_warn(format!("rtc wakealarm clear failed: {e}"));
            } else {
                self.transition.rtc_wakealarm_armed = false;
            }
        }
    }

    pub(super) fn abort_low_power(&mut self, bus: &mut dyn Bus, why: &str) {
        self.log_warn(format!("abort low power: {why}"));
        self.enable_modem(bus);
        self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
    }

    fn handle_wakeup_after_suspend(&mut self, irq: &str, bus: &mut dyn Bus) {
        log::info!("resumed from suspend; wake IRQ={irq}");
        self.remote_access.grace_until = self.now_ms + self.cfg.remote_access_grace_ms;
        self.remote_access.grace_recheck_at = Some(self.remote_access.grace_until);
        // The wake must restore the modem the suspend disabled. Clearing the
        // flag without telling scootie-modem left it off until the next vehicle
        // state change or a service restart (a silent no-connectivity board
        // after every early wake). `enable_modem` queues the command and only
        // acts when it actually disabled the module.
        self.enable_modem(bus);
        self.refresh_battery_after_wake(bus);
        let ev = if irq == self.cfg.rtc_wakeup_irq {
            EV_WAKEUP_RTC
        } else {
            EV_WAKEUP
        };
        self.enqueue(Event::with(
            ev,
            Payload::Wakeup {
                reason: irq.to_string(),
            },
        ));
    }

    fn refresh_battery_after_wake(&mut self, bus: &mut dyn Bus) {
        if let Some(v) = get_field(bus, StateKey::Battery0, F_STATE) {
            self.transition.battery0 = v;
        }
        if let Some(v) = get_field(bus, StateKey::Battery1, F_STATE) {
            self.transition.battery1 = v;
        }
    }

    pub(super) fn explicit_hibernate_state(
        &mut self,
        target: &str,
        bus: &mut dyn Bus,
    ) -> Result<String, String> {
        let state = match get_field(bus, StateKey::Vehicle, F_STATE) {
            Some(s) => s,
            None => return Err("cannot read vehicle state".into()),
        };
        if state != VEHICLE_STANDBY && state != VEHICLE_PARKED {
            return Err(format!(
                "vehicle must be parked or in stand-by (is {state})"
            ));
        }
        if state == VEHICLE_PARKED
            && inhibitor::has_blocking(&self.inhibitors, target)
            && !inhibitor::only_modem_blocking(&self.inhibitors, target)
        {
            return Err("vehicle preparation blocked by power inhibitor".into());
        }
        Ok(state)
    }

    pub(super) fn prepare_explicit_hibernate(&mut self, state: &str, bus: &mut dyn Bus) {
        self.transition.request_seq += 1;
        let id = format!("{}-{}", self.now_ms, self.transition.request_seq);
        self.transition.hibernate_request_id = id.clone();
        let status = if state == VEHICLE_PARKED {
            "preparing-vehicle"
        } else {
            "preparing-power"
        };
        self.publish(
            bus,
            StateKey::PowerManager,
            &[
                (F_HIBERNATE_REQUEST_ID, id.as_str()),
                (F_HIBERNATE_STATUS, status),
                (F_HIBERNATE_ERROR, ""),
            ],
        );
        if state == VEHICLE_STANDBY {
            return;
        }
        if bus
            .queue_send(
                Q_SCOOTER_STATE,
                format!("prepare-hibernate:{id}").as_bytes(),
            )
            .is_ok()
        {
            // Arm the preparation timeout only after the queue send succeeds;
            // a failed send leaves the request outstanding with no deadline.
            self.transition.prep_deadline_ms = Some(self.now_ms + HIBERNATE_PREP_TIMEOUT_MS);
        }
    }

    pub(super) fn clear_hibernate_request(
        &mut self,
        status: &str,
        reason: &str,
        bus: &mut dyn Bus,
    ) {
        self.transition.prep_deadline_ms = None;
        if !self.transition.hibernate_request_id.is_empty() {
            self.transition.hibernate_request_id.clear();
            self.publish(bus, StateKey::PowerManager, &[(F_HIBERNATE_REQUEST_ID, "")]);
            self.publish(
                bus,
                StateKey::PowerManager,
                &[(F_HIBERNATE_STATUS, status), (F_HIBERNATE_ERROR, reason)],
            );
        }
        if self.wake_timer.hibernate_for_wake_seconds > 0 || self.wake_timer.armed {
            self.publish(bus, StateKey::PowerManager, &[(F_WAKE_TIMER_SECONDS, "0")]);
        }
        self.wake_timer.hibernate_for_wake_seconds = 0;
        self.wake_timer.armed = false;
        self.wake_timer.awaiting = false;
    }
}
