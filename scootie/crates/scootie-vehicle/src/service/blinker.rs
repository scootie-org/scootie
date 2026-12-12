//! Blinker state machine and DBC LP5562 30 Hz LED mirror.

#[cfg(test)]
use std::path::Path;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;

use crate::consts::*;
use crate::device::VehicleHardware;
use crate::led_curves;

use super::Service;

/// The blinker switch position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Blinker {
    Off,
    Left,
    Right,
    Both,
}

impl Blinker {
    pub(super) fn wire(self) -> &'static str {
        match self {
            Blinker::Off => "off",
            Blinker::Left => "left",
            Blinker::Right => "right",
            Blinker::Both => "both",
        }
    }
}

impl Service {
    pub(super) fn blinker_change(
        &mut self,
        channel: &str,
        value: bool,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // The other switch's *current* level: the harness drives it through the
        // same facade the service reads.
        let (left, right) = if channel == IN_BLINKER_LEFT {
            (value, self.read(dev, IN_BLINKER_RIGHT))
        } else {
            (self.read(dev, IN_BLINKER_LEFT), value)
        };

        let prev = self.blinker;
        let (state, cue) = match (left, right) {
            (true, true) => (Blinker::Both, CUE_BLINK_BOTH),
            (false, true) => (Blinker::Right, CUE_BLINK_RIGHT),
            (true, false) => (Blinker::Left, CUE_BLINK_LEFT),
            (false, false) => (Blinker::Off, CUE_BLINK_NONE),
        };
        if state == prev && state != Blinker::Off {
            self.publish_button_edge(channel, value, bus);
            return;
        }
        self.blinker = state;
        self.blinker_tick_at = None;

        if state == Blinker::Off {
            self.cue(dev, cue);
            self.dbc_led_stop(dev);
            self.blinker_start_ms = 0;
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("blinker:switch".into(), Val::Text("off".into()))],
            );
            self.publish_button_edge(channel, value, bus);
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("blinker:state".into(), Val::Text("off".into()))],
            );
            return;
        }

        // Switching between active blinker sides (e.g. Left <-> Right or
        // Both -> Left) must clear the previous side's channels first so the
        // old and new fades never overlap.
        if prev != Blinker::Off && prev != state {
            self.cue(dev, CUE_BLINK_NONE);
        }
        self.blinker_start_ms = self.now;
        self.cue(dev, cue);
        self.dbc_led_begin(cue, dev);
        self.blinker_tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "blinker:switch".into(),
                Val::Text(self.blinker.wire().into()),
            )],
        );
        // The event names the *channel edge*, not the combined state, so a
        // hazard pair releasing one side still reports `blinker:right:off`.
        self.publish_button_edge(channel, value, bus);
        self.note(format!("bus:vehicle.blinker:state={}", self.blinker.wire()));
        // Write the start-time anchor only for a live, non-zero start; the
        // dashboard reads a missing/zero anchor as "no phase".
        let nanos = self.wall_ms().saturating_mul(1_000_000);
        if nanos > 0 {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[
                    (
                        "blinker:state".into(),
                        Val::Text(self.blinker.wire().into()),
                    ),
                    ("blinker:start_nanos".into(), Val::Text(nanos.to_string())),
                ],
            );
        } else {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[(
                    "blinker:state".into(),
                    Val::Text(self.blinker.wire().into()),
                )],
            );
        }
    }

    pub(super) fn blinker_off(&mut self, dev: &mut dyn VehicleHardware, bus: &mut dyn Bus) {
        if self.blinker == Blinker::Off {
            return;
        }
        self.blinker = Blinker::Off;
        self.blinker_tick_at = None;
        self.dbc_led_stop(dev);
        self.blinker_start_ms = 0;
        self.cue(dev, CUE_BLINK_NONE);
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[
                ("blinker:switch".into(), Val::Text("off".into())),
                ("blinker:state".into(), Val::Text("off".into())),
            ],
        );
    }

    pub(super) fn restore_blinker(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if self.read(dev, IN_BLINKER_LEFT) {
            self.blinker_change(IN_BLINKER_LEFT, true, bus, dev);
        } else if self.read(dev, IN_BLINKER_RIGHT) {
            self.blinker_change(IN_BLINKER_RIGHT, true, bus, dev);
        }
    }

    pub(super) fn blinker_request(
        &mut self,
        state: &str,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        match state {
            "off" => {
                self.blinker = Blinker::Off;
                self.blinker_tick_at = None;
                self.dbc_led_stop(dev);
                self.blinker_start_ms = 0;
                self.cue(dev, CUE_BLINK_NONE);
                let _ = bus.state_push(
                    StateKey::Vehicle,
                    &[("blinker:state".into(), Val::Text("off".into()))],
                );
            }
            "left" | "right" | "both" => {
                let (b, cue) = match state {
                    "left" => (Blinker::Left, CUE_BLINK_LEFT),
                    "right" => (Blinker::Right, CUE_BLINK_RIGHT),
                    _ => (Blinker::Both, CUE_BLINK_BOTH),
                };
                if self.blinker == b {
                    return;
                }
                if self.blinker != Blinker::Off {
                    self.cue(dev, CUE_BLINK_NONE);
                }
                self.blinker = b;
                self.blinker_start_ms = self.now;
                self.cue(dev, cue);
                self.dbc_led_begin(cue, dev);
                self.blinker_tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
                let nanos = self.wall_ms().saturating_mul(1_000_000);
                let mut fields = vec![
                    ("blinker:switch".into(), Val::Text(state.into())),
                    ("blinker:state".into(), Val::Text(state.into())),
                ];
                if nanos > 0 {
                    fields.push(("blinker:start_nanos".into(), Val::Text(nanos.to_string())));
                }
                let _ = bus.state_push(StateKey::Vehicle, &fields);
            }
            _ => {}
        }
    }

    /// Load the fade/cue library from the shipped directories. The binary does
    /// this once at start; a missing tree leaves the square fallback in place.
    pub fn load_led_curves(&mut self) {
        self.led_curves = led_curves::CurveLibrary::load_default();
    }

    /// Load from explicit directories (tests, and a board with a different
    /// curve root).
    #[cfg(test)]
    pub fn load_led_curves_from(&mut self, fades_dir: &Path, cues_dir: &Path) {
        self.led_curves = led_curves::CurveLibrary::load_from_dirs(fades_dir, cues_dir);
    }

    /// Arm the DBC mirror for a blinker run. Captures the setting at start and
    /// writes the first sample immediately, so a run that starts disabled stays
    /// silent even if the setting turns on mid-cycle.
    fn dbc_led_begin(&mut self, cue: u8, dev: &mut dyn VehicleHardware) {
        // Write 0 before starting the replacement run so a mid-run setting
        // disable cannot leave the chip latched at the last brightness. Unarmed
        // runs make this a no-op.
        self.dbc_led_stop(dev);
        self.dbc_led_at = None;
        self.dbc_led_last = None;
        self.dbc_led_fade = self.led_curves.first_fade_for_cue(i32::from(cue)).cloned();
        self.dbc_led_color = if self.blinker == Blinker::Both {
            "blinker_red"
        } else {
            "blinker_green"
        };
        self.dbc_led_run = self.dbc_blinker_led;
        if !self.dbc_led_run {
            return;
        }
        // Always write the first sample immediately, even when it is zero.
        let brightness = self.dbc_led_brightness();
        self.dbc_led_write(dev, brightness);
        self.dbc_led_at = Some(self.now + T_DBC_LED_SAMPLE);
    }

    /// Write the single off sample when a run stops. Runs that never armed
    /// (setting disabled at start) write nothing at all.
    pub(super) fn dbc_led_stop(&mut self, dev: &mut dyn VehicleHardware) {
        self.dbc_led_at = None;
        self.dbc_led_fade = None;
        let armed = self.dbc_led_run;
        self.dbc_led_run = false;
        self.dbc_led_last = None;
        if !armed {
            return;
        }
        self.dbc_led_write(dev, 0);
    }

    /// The brightness for the current cycle position: the cue's first fade
    /// with gamma squaring (`(duty * duty * 255) as u8`), or a 50% square wave
    /// fallback when no curve file is loaded.
    pub(super) fn dbc_led_brightness(&self) -> u8 {
        let cycle = self.cfg.blinker_cycle_ms.max(1);
        let position = self.now.saturating_sub(self.blinker_start_ms) % cycle;
        match &self.dbc_led_fade {
            Some(fade) => led_curves::gamma_brightness(fade.duty_at(position)),
            None if position < cycle / 2 => 255,
            None => 0,
        }
    }

    pub(super) fn dbc_led_write(&mut self, dev: &mut dyn VehicleHardware, brightness: u8) {
        self.note(format!("dbc_led:{}={brightness}", self.dbc_led_color));
        self.dbc_led_last = Some(brightness);
        if let Err(e) = dev.set_dbc_led(self.dbc_led_color, brightness) {
            if !self.dbc_led_warned {
                self.dbc_led_warned = true;
                log::warn!("DBC LED unavailable; blinker mirror continues without it: {e:?}");
            }
        }
    }
}
