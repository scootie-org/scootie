//! Bus state publishing and tag-frame freshness tracking.

use super::{Env, Reader, Tk};
use crate::data::{status_frame_changed, BmsData};
use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

impl Reader {
    pub(super) fn battery_key(&self) -> StateKey {
        if self.index == 0 {
            StateKey::Battery0
        } else {
            StateKey::Battery1
        }
    }

    fn note_frame_freshness(&mut self) {
        if !self.fresh.unconfirmed {
            return;
        }
        if !self.fresh.have_frame {
            self.fresh.frame = self.data.clone();
            self.fresh.have_frame = true;
            return;
        }
        if status_frame_changed(&self.data, &self.fresh.frame) {
            self.fresh.unconfirmed = false;
            self.clear_timer(Tk::Confirm);
            return;
        }
        if self.fresh.expired(self.now) {
            self.fresh.unconfirmed = false;
            self.clear_timer(Tk::Confirm);
            return;
        }
        self.arm_confirm_read();
    }

    pub(super) fn publish_power_state(&mut self, env: &mut Env) -> bool {
        self.sync_now();
        let off = self
            .admission
            .lock()
            .power_confirmed_off(self.index, self.now);
        if self.published_generation != env.bus.generation() {
            self.published_power_off = None;
        }
        if self.published_power_off == Some(off) {
            return true;
        }
        if env
            .bus
            .state_push(
                self.battery_key(),
                &[("power-confirmed-off".into(), Val::Bool(off))],
            )
            .is_ok()
        {
            self.published_power_off = Some(off);
            self.published_generation = env.bus.generation();
            true
        } else {
            false
        }
    }

    /// The `battery:N` fields whose value changed since the last publish.
    /// Sending only changed fields avoids redundant IPC and allocations;
    /// `resync` forces a full push after a reconnect, where the broker's copy
    /// may predate this session.
    fn changed_fields(&self, prev: &BmsData, off: bool, resync: bool) -> Vec<(String, Val)> {
        let d = &self.data;
        let mut out: Vec<(String, Val)> = Vec::with_capacity(20);
        let text = |k: &str, v: String| (k.to_string(), Val::Text(v));
        if resync || d.present != prev.present {
            out.push(text("present", d.present.to_string()));
        }
        if resync || self.published_power_off != Some(off) {
            out.push(("power-confirmed-off".to_string(), Val::Bool(off)));
        }
        if resync || d.state != prev.state {
            out.push(text("state", d.state.as_str().into()));
        }
        if resync || d.voltage != prev.voltage {
            out.push(text("voltage", d.voltage.to_string()));
        }
        if resync || d.current != prev.current {
            out.push(text("current", d.current.to_string()));
        }
        if resync || d.charge != prev.charge {
            out.push(text("charge", d.charge.to_string()));
        }
        if resync || d.temperature != prev.temperature {
            for (i, temp) in d.temperature.iter().enumerate() {
                out.push(text(&format!("temperature:{i}"), temp.to_string()));
            }
        }
        if resync || d.temperature_state != prev.temperature_state {
            out.push(text(
                "temperature-state",
                d.temperature_state.as_str().into(),
            ));
        }
        if resync || d.cycle_count != prev.cycle_count {
            out.push(text("cycle-count", d.cycle_count.to_string()));
        }
        if resync || d.state_of_health != prev.state_of_health {
            out.push(text("state-of-health", d.state_of_health.to_string()));
        }
        if resync || d.remaining_capacity != prev.remaining_capacity {
            out.push(text("remaining-capacity", d.remaining_capacity.to_string()));
        }
        if resync || d.full_capacity != prev.full_capacity {
            out.push(text("full-capacity", d.full_capacity.to_string()));
        }
        if resync || d.fault_code != prev.fault_code {
            out.push(text("fault-code", d.fault_code.to_string()));
        }
        if resync || d.low_soc != prev.low_soc {
            out.push(text("low-soc", d.low_soc.to_string()));
        }
        if resync || d.serial_number != prev.serial_number {
            out.push(text("serial-number", d.serial_number.clone()));
        }
        if resync || d.manufacturing_date != prev.manufacturing_date {
            out.push(text("manufacturing-date", d.manufacturing_date.clone()));
        }
        if resync || d.fw_version != prev.fw_version {
            out.push(text("fw-version", d.fw_version.clone()));
        }
        out
    }

    pub(super) fn publish_status(&mut self, env: &mut Env) {
        self.note_frame_freshness();
        // The shared admission coordinator gates BEFORE every ON. A cached bus
        // voltage must not turn off an established supply after activation.
        self.sync_now();
        let off = self
            .admission
            .lock()
            .power_confirmed_off(self.index, self.now);
        let resync =
            self.published_generation != env.bus.generation() || self.published_power_off.is_none();
        let payload = self.changed_fields(&self.prev_data, off, resync);
        if payload.is_empty() {
            // Nothing measured moved: no IPC at all, as `ipc_tx_send` did.
            self.prev_data = self.data.clone();
            return;
        }
        log::debug!(
            "battery {}: publish {} field(s) state={:?} soc={} voltage={}mV current={}mA temp={:?}",
            self.index,
            payload.len(),
            self.data.state,
            self.data.charge,
            self.data.voltage,
            self.data.current,
            self.data.temperature
        );
        if env.bus.state_push(self.battery_key(), &payload).is_ok() {
            self.published_power_off = Some(off);
            self.published_generation = env.bus.generation();
            self.prev_data = self.data.clone();
        }
    }
}
