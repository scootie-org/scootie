//! `usb0` recovery gate policy, polling resolver, and boot failsafe.

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;

use crate::device::VehicleHardware;

use super::Service;

/// The resolved `usb0` recovery gate state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usb0Gate {
    Unknown,
    Open,
    Closed,
}

impl Usb0Gate {
    pub fn wire(self) -> &'static str {
        match self {
            Usb0Gate::Unknown => "unknown",
            Usb0Gate::Open => "open",
            Usb0Gate::Closed => "closed",
        }
    }
}

impl Service {
    /// Apply the `usb0` gate now if the pairing counts are already known,
    /// otherwise poll for them up to the wait deadline, then open the gate on
    /// timeout (if `scootie-keycard` never published, locking the recovery path
    /// away would be the worst failure mode).
    pub(super) fn resolve_usb0_from_policy(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.refresh_keycard_counts(bus);
        let gate = self.usb0_gate_state();
        if gate != Usb0Gate::Unknown {
            let policy = self.settings.usb0_policy.clone();
            self.record_journal_fmt(|| format!("usb0:policy={policy} gate={}", gate.wire()));
            self.apply_usb0_gate(bus, dev, gate);
            return;
        }
        let policy = self.settings.usb0_policy.clone();
        self.record_journal_fmt(|| format!("usb0:policy={policy} gate=unknown, waiting"));
        self.usb0.resolve_at = Some(self.now + self.cfg.usb0_gate_poll_ms);
        self.usb0.hard_deadline = Some(self.now + self.cfg.usb0_gate_wait_ms);
    }

    /// Evaluate the `usb0` gate: a non-`auto` policy means always-on; `auto`
    /// closes the gate (disabling `usb0` in standby) once onboarding is
    /// completed or keycard pairing thresholds are met.
    pub(super) fn usb0_gate_state(&self) -> Usb0Gate {
        if self.settings.usb0_policy != "auto" {
            return Usb0Gate::Open;
        }
        if self.settings.onboarding_completed {
            return Usb0Gate::Closed;
        }
        let (Some(master), Some(authorized)) = (
            self.usb0.keycard_master_count,
            self.usb0.keycard_authorized_count,
        ) else {
            return Usb0Gate::Unknown;
        };
        if master >= 1 && authorized >= 1 {
            return Usb0Gate::Closed;
        }
        if authorized >= 2 {
            return Usb0Gate::Closed;
        }
        Usb0Gate::Open
    }

    pub(super) fn reapply_usb0_gate(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let gate = self.usb0_gate_state();
        match gate {
            Usb0Gate::Open => {
                let _ = dev.set_usb0(true);
            }
            Usb0Gate::Closed => {
                let powered = bus
                    .state_get(StateKey::Vehicle)
                    .ok()
                    .and_then(|h| field_text(&h, "dashboard:power"))
                    .map(|v| v == "on")
                    .unwrap_or(false);
                let _ = dev.set_usb0(powered);
                self.usb0.resolve_at = None;
                self.usb0.hard_deadline = None;
            }
            Usb0Gate::Unknown => {}
        }
        self.record_usb0_gate(bus, gate);
    }

    /// Record the resolved gate on the bus: an unresolved gate is deliberately
    /// never published so the boot failsafe can read the field's absence as
    /// "no decision yet". A repeated resolution of the same gate is not a new
    /// decision, so a rail transition re-notes nothing.
    pub(super) fn record_usb0_gate(&mut self, bus: &mut dyn Bus, gate: Usb0Gate) {
        if gate == Usb0Gate::Unknown || self.usb0.gate == gate {
            return;
        }
        self.usb0.gate = gate;
        self.record_journal_fmt(|| format!("bus:system.usb0-gate={}", gate.wire()));
        let _ = bus.state_push(
            StateKey::System,
            &[("usb0-gate".into(), Val::Text(gate.wire().into()))],
        );
    }

    /// Drive the `usb0` link and record the gate decision. A closed gate leaves
    /// the link alone — `set_power` owns it from there.
    pub(super) fn apply_usb0_gate(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        gate: Usb0Gate,
    ) {
        if gate == Usb0Gate::Open {
            self.record_journal("usb0:link=up");
            let _ = dev.set_usb0(true);
        }
        self.record_usb0_gate(bus, gate);
        self.usb0.resolve_at = None;
        self.usb0.hard_deadline = None;
    }

    /// The boot failsafe. The recorded field on the bus — not the in-memory
    /// gate — is the authority: a decision recorded by any path (gate
    /// resolution, a rail transition, a previous writer) means the failsafe
    /// must stand down. Only a genuinely absent field raises the link.
    pub(super) fn on_usb0_failsafe(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let recorded = bus
            .state_get(StateKey::System)
            .ok()
            .and_then(|h| field_text(&h, "usb0-gate"))
            .filter(|v| !v.is_empty());
        if recorded.is_some() {
            self.record_journal("usb0:failsafe cleared (gate already recorded)");
            return;
        }
        log::warn!("usb0: no gate decision 120 s after start; raising usb0 for recovery");
        self.record_journal("usb0:FAILSAFE no gate decision, opening");
        // The failsafe concludes the resolution: left armed, the count wait
        // would open a second time at its own hard deadline.
        self.usb0.resolve_at = None;
        self.usb0.hard_deadline = None;
        self.apply_usb0_gate(bus, dev, Usb0Gate::Open);
    }

    pub(super) fn refresh_keycard_counts(&mut self, bus: &mut dyn Bus) {
        if let Ok(h) = bus.state_get(StateKey::System) {
            if let Some(v) = field_text(&h, "keycard-master-count") {
                self.usb0.keycard_master_count = v.parse().ok();
            }
            if let Some(v) = field_text(&h, "keycard-authorized-count") {
                self.usb0.keycard_authorized_count = v.parse().ok();
            }
        }
    }
}
