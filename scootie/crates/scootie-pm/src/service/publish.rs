//! Modem enable/disable command flushing, wake-timer configuration accessors,
//! and broker state/inhibitor publishing.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::fsm::*;
use crate::inhibitor;

use super::Service;

impl Service {
    pub(super) fn disable_modem(&mut self, bus: &mut dyn Bus) {
        if self.transition.modem_disabled {
            return;
        }
        self.transition.modem_disabled = true;
        self.transition.modem_command_pending = Some(false);
        self.flush_modem_command(bus);
    }

    pub(super) fn resend_disable_modem(&mut self, bus: &mut dyn Bus) {
        self.transition.modem_disabled = true;
        self.transition.modem_command_pending = Some(false);
        self.flush_modem_command(bus);
    }

    pub(super) fn enable_modem(&mut self, bus: &mut dyn Bus) {
        if !self.transition.modem_disabled {
            return;
        }
        self.transition.modem_disabled = false;
        self.transition.modem_command_pending = Some(true);
        self.flush_modem_command(bus);
    }

    /// The command may have reached the broker even if its response was lost.
    /// Retrying the latest desired state is safe: enable/disable are idempotent.
    pub(super) fn flush_modem_command(&mut self, bus: &mut dyn Bus) {
        let Some(enabled) = self.transition.modem_command_pending else {
            return;
        };
        let command = if enabled { "enable" } else { "disable" };
        if bus.queue_send(Q_MODEM, command.as_bytes()).is_ok() {
            self.log_info(format!("modem:{command}"));
            self.transition.modem_command_pending = None;
        }
    }

    // -------------------------------------------------------------- publishing

    pub(super) fn wake_timer_max_seconds(&self) -> u32 {
        if self.wake_timer.max_override == 0 {
            self.cfg.wake_timer_max_seconds
        } else {
            self.wake_timer.max_override
        }
    }

    pub(super) fn wake_timer_ack_timeout(&self) -> u64 {
        if self.wake_timer.ack_timeout_override_ms == 0 {
            self.cfg.wake_timer_ack_timeout_ms
        } else {
            self.wake_timer.ack_timeout_override_ms
        }
    }

    pub(super) fn publish(&mut self, bus: &mut dyn Bus, key: StateKey, fields: &[(&str, &str)]) {
        let owned: Vec<(String, Val)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
            .collect();
        let _ = bus.state_push(key, &owned);
    }

    pub(super) fn set_state(&mut self, label: &str, force: bool, bus: &mut dyn Bus) {
        if !force && self.published_state.as_deref() == Some(label) {
            return;
        }
        self.published_state = Some(label.to_string());
        #[cfg(test)]
        self.published_states.push(label.to_string());
        self.publish(bus, StateKey::PowerManager, &[(F_STATE, label)]);
    }

    pub(super) fn notify_state(&mut self, state: StateId, bus: &mut dyn Bus) {
        let label = match state {
            S_RUNNING => "running".to_string(),
            S_PRE_SUSPEND => format!("{}-pending", map_power_state(&self.transition.target)),
            S_SUSPEND_IMMINENT | S_LOW_POWER_IMMINENT | S_WAITING_INHIBITORS => {
                map_power_state(&format!("{}-imminent", self.transition.target))
            }
            S_ISSUING_LOW_POWER => {
                if self.wake_timer.awaiting {
                    map_power_state(&format!("{}-imminent", self.transition.target))
                } else {
                    map_power_state(&self.transition.target)
                }
            }
            _ => return,
        };
        self.set_state(&label, false, bus);
    }

    /// The `power-manager:busy-services` snapshot: one field per inhibitor,
    /// keyed by the `power:inhibits` member verbatim, value = type. A removed
    /// member's field is deleted via `Val::Absent` so the hash stays in sync
    /// atomically. The producer's own member is also its acknowledgement key.
    pub(super) fn publish_inhibitors(&mut self, bus: &mut dyn Bus) {
        log::info!(
            "power inhibitors changed count={} blocking={}",
            self.inhibitors.len(),
            inhibitor::has_blocking_for(
                &self.inhibitors,
                &self.transition.target,
                self.battery_guard.automatic_last_ditch,
            )
        );
        let current: Vec<String> = self.inhibitors.iter().map(|i| i.member.clone()).collect();
        let mut fields: Vec<(String, Val)> = self
            .inhibitors
            .iter()
            .map(|i| (i.member.clone(), Val::Text(i.kind.wire().to_string())))
            .collect();
        for gone in &self.published_busy {
            if !current.contains(gone) {
                fields.push((gone.clone(), Val::Absent));
            }
        }
        self.published_busy = current;
        let _ = bus.state_push(StateKey::PowerManagerBusy, &fields);
    }
}
