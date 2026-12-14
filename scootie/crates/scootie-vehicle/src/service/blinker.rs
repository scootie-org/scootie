//! Blinker state machine, DBC LP5562 30 Hz LED mirror, and single-owner
//! `scooter:led:ring` override arbitration.

#[cfg(test)]
use std::path::Path;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;
use crate::consts::*;
use crate::device::VehicleHardware;
use crate::led_curves;

use super::{BlinkerMirrorState, Service};

/// The blinker switch position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Blinker {
    Off,
    Left,
    Right,
    Both,
}

/// Next hardware replay deadline on the fixed phase grid anchored at the
/// original blinker start.
///
/// The replay that just fired was scheduled for `due`. Advance one cycle; if
/// the scheduler is already at or past that next deadline, skip whole cycles
/// so the next replay is strictly in the future without replaying a burst.
pub(super) fn next_blinker_replay_ms(due: u64, now: u64, cycle_ms: u64) -> u64 {
    let cycle = cycle_ms.max(1);
    let next = due.saturating_add(cycle);
    if next > now {
        return next;
    }
    let behind = now - next;
    next.saturating_add((behind / cycle + 1).saturating_mul(cycle))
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

/// Active LP5562 ring LED override driven via `scooter:led:ring`.
///
/// While present, this override takes priority over blinker mirroring on the
/// DBC LP5562; blink toggling runs on [`Service::next_deadline`] with zero
/// background threads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RingOverride {
    Solid {
        color: &'static str,
        brightness: u8,
    },
    Blink {
        color: &'static str,
        brightness: u8,
        interval_ms: u64,
        on: bool,
        next_toggle_at: u64,
    },
}

impl BlinkerMirrorState {
    pub(super) fn ring_next_deadline(&self) -> Option<u64> {
        match &self.ring_override {
            Some(RingOverride::Blink { next_toggle_at, .. }) => Some(*next_toggle_at),
            _ => None,
        }
    }
}

/// Parse a `scooter:led:ring` color token: either a named colour (`amber`,
/// `green`, `red`, `yellow`, `orange`, `off`) or an `R,G,B` decimal triple.
/// Returns `Ok(None)` for explicit off / `(0,0,0)`, `Ok(Some((color, brightness)))`
/// for a lit colour, or `Err(())` for an invalid token.
fn parse_ring_color(spec: &str) -> Result<Option<(&'static str, u8)>, ()> {
    match spec {
        "off" => return Ok(None),
        "amber" | "yellow" | "orange" => return Ok(Some(("amber", 255))),
        "green" => return Ok(Some(("green", 255))),
        "red" => return Ok(Some(("red", 255))),
        _ => {}
    }
    let mut parts = spec.split(',');
    let (Some(r), Some(g), Some(b), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(());
    };
    let r: u8 = r.parse().map_err(|_| ())?;
    let g: u8 = g.parse().map_err(|_| ())?;
    let b: u8 = b.parse().map_err(|_| ())?;
    let brightness = r.max(g).max(b);
    if brightness == 0 {
        return Ok(None);
    }
    // Map RGB to the LP5562's physical Amber/Green/Red channels.
    let color = if r > 0 && g > 0 && b == 0 {
        "amber"
    } else if r >= g && r >= b {
        "red"
    } else if g >= r && g >= b {
        "green"
    } else {
        "amber"
    };
    Ok(Some((color, brightness)))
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

        let prev = self.blinker.blinker;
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
        self.blinker.blinker = state;
        self.blinker.tick_at = None;

        if state == Blinker::Off {
            self.cue(dev, cue);
            self.dbc_led_stop(dev);
            self.blinker.start_ms = 0;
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
        self.blinker.start_ms = self.now;
        self.cue(dev, cue);
        self.dbc_led_begin(cue, dev);
        self.blinker.tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
        let wire = self.blinker.blinker.wire();
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[("blinker:switch".into(), Val::Text(wire.into()))],
        );
        // The event names the *channel edge*, not the combined state, so a
        // hazard pair releasing one side still reports `blinker:right:off`.
        self.publish_button_edge(channel, value, bus);
        self.record_journal_fmt(|| format!("bus:vehicle.blinker:state={wire}"));
        // Write the start-time anchor only for a live, non-zero start; the
        // dashboard reads a missing/zero anchor as "no phase".
        let nanos = self.wall_ms().saturating_mul(1_000_000);
        if nanos > 0 {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[
                    ("blinker:state".into(), Val::Text(wire.into())),
                    ("blinker:start_nanos".into(), Val::Text(nanos.to_string())),
                ],
            );
        } else {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("blinker:state".into(), Val::Text(wire.into()))],
            );
        }
    }

    pub(super) fn blinker_off(&mut self, dev: &mut dyn VehicleHardware, bus: &mut dyn Bus) {
        if self.blinker.blinker == Blinker::Off {
            return;
        }
        self.blinker.blinker = Blinker::Off;
        self.blinker.tick_at = None;
        self.dbc_led_stop(dev);
        self.blinker.start_ms = 0;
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
                self.blinker.blinker = Blinker::Off;
                self.blinker.tick_at = None;
                self.dbc_led_stop(dev);
                self.blinker.start_ms = 0;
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
                if self.blinker.blinker == b {
                    return;
                }
                if self.blinker.blinker != Blinker::Off {
                    self.cue(dev, CUE_BLINK_NONE);
                }
                self.blinker.blinker = b;
                self.blinker.start_ms = self.now;
                self.cue(dev, cue);
                self.dbc_led_begin(cue, dev);
                self.blinker.tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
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
        self.blinker.led_curves = led_curves::CurveLibrary::load_default();
    }

    /// Load from explicit directories (tests, and a board with a different
    /// curve root).
    #[cfg(test)]
    pub fn load_led_curves_from(&mut self, fades_dir: &Path, cues_dir: &Path) {
        self.blinker.led_curves = led_curves::CurveLibrary::load_from_dirs(fades_dir, cues_dir);
    }

    /// Arm the DBC mirror for a blinker run. Captures the setting at start and
    /// writes the first sample immediately, so a run that starts disabled stays
    /// silent even if the setting turns on mid-cycle.
    fn dbc_led_begin(&mut self, cue: u8, dev: &mut dyn VehicleHardware) {
        // Write 0 before starting the replacement run so a mid-run setting
        // disable cannot leave the chip latched at the last brightness. Unarmed
        // runs make this a no-op.
        self.dbc_led_stop(dev);
        self.blinker.dbc_led_at = None;
        self.blinker.dbc_led_last = None;
        self.blinker.dbc_led_fade = self
            .blinker
            .led_curves
            .first_fade_for_cue(i32::from(cue))
            .cloned();
        self.blinker.dbc_led_color = if self.blinker.blinker == Blinker::Both {
            "blinker_red"
        } else {
            "blinker_green"
        };
        self.blinker.dbc_led_run = self.settings.dbc_blinker_led;
        if !self.blinker.dbc_led_run {
            return;
        }
        self.blinker.boot_led_off_at = None;
        // Always write the first sample immediately, even when it is zero
        // (suppressed if a ring override currently owns the LP5562).
        let brightness = self.dbc_led_brightness();
        self.dbc_led_write(dev, brightness);
        self.blinker.dbc_led_at = Some(self.now + T_DBC_LED_SAMPLE);
    }

    /// Write the single off sample when a run stops. Runs that never armed
    /// (setting disabled at start) write nothing at all.
    pub(super) fn dbc_led_stop(&mut self, dev: &mut dyn VehicleHardware) {
        self.blinker.dbc_led_at = None;
        self.blinker.dbc_led_fade = None;
        let armed = self.blinker.dbc_led_run;
        self.blinker.dbc_led_run = false;
        self.blinker.dbc_led_last = None;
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
        let position = self.now.saturating_sub(self.blinker.start_ms) % cycle;
        match &self.blinker.dbc_led_fade {
            Some(fade) => led_curves::gamma_brightness(fade.duty_at(position)),
            None if position < cycle / 2 => 255,
            None => 0,
        }
    }

    pub(super) fn dbc_led_write(&mut self, dev: &mut dyn VehicleHardware, brightness: u8) {
        if self.blinker.ring_override.is_some() {
            return;
        }
        let color = self.blinker.dbc_led_color;
        self.record_journal_fmt(|| format!("dbc_led:{color}={brightness}"));
        self.blinker.dbc_led_last = Some(brightness);
        self.write_dbc_led_hw(dev, color, brightness);
    }

    pub(super) fn boot_led_ready(&mut self, dev: &mut dyn VehicleHardware) {
        if self.blinker.ring_override.is_some()
            || (self.blinker.dbc_led_run && self.blinker.blinker != Blinker::Off)
        {
            return;
        }
        self.refresh_clock();
        self.write_dbc_led_hw(dev, "green", 255);
        self.blinker.boot_led_off_at = Some(self.now + T_BOOT_LED_OFF);
    }

    pub(super) fn write_dbc_led_hw(
        &mut self,
        dev: &mut dyn VehicleHardware,
        color: &str,
        brightness: u8,
    ) {
        if let Err(e) = dev.set_dbc_led(color, brightness) {
            if !self.blinker.dbc_led_warned {
                self.blinker.dbc_led_warned = true;
                log::warn!("DBC LED unavailable; ring/blinker output continues without it: {e:?}");
            }
        }
    }

    /// Handle a local-only `scooter:led:ring` command:
    /// - `"off"` — release the ring override (resuming blinker mirroring if live,
    ///   otherwise driving the LP5562 dark).
    /// - `"rgb:<color|R,G,B>"` — hold a solid colour on the LP5562 ring.
    /// - `"blink:<color|R,G,B>:<interval_ms>"` — blink the colour via the main
    ///   service deadline loop (no extra thread).
    pub(super) fn ring_led_request(&mut self, payload: &str, dev: &mut dyn VehicleHardware) {
        self.blinker.boot_led_off_at = None;
        if payload == "off" {
            self.ring_led_clear(dev);
            return;
        }
        if let Some(spec) = payload.strip_prefix("rgb:") {
            match parse_ring_color(spec) {
                Ok(None) => self.ring_led_clear(dev),
                Ok(Some((color, brightness))) => {
                    self.blinker.ring_override = Some(RingOverride::Solid { color, brightness });
                    self.record_journal_fmt(|| format!("led-ring:{color}={brightness}"));
                    self.write_dbc_led_hw(dev, color, brightness);
                }
                Err(()) => {
                    log::debug!("led-ring: invalid payload {payload:?}");
                    self.record_journal_fmt(|| format!("led-ring: invalid payload {payload:?}"));
                }
            }
            return;
        }
        if let Some(rest) = payload.strip_prefix("blink:") {
            let mut parts = rest.split(':');
            if let (Some(spec), Some(interval_str), None) =
                (parts.next(), parts.next(), parts.next())
            {
                if let (Ok(parsed), Ok(interval_ms)) =
                    (parse_ring_color(spec), interval_str.parse::<u64>())
                {
                    if interval_ms > 0 {
                        match parsed {
                            None => self.ring_led_clear(dev),
                            Some((color, brightness)) => {
                                self.blinker.ring_override = Some(RingOverride::Blink {
                                    color,
                                    brightness,
                                    interval_ms,
                                    on: true,
                                    next_toggle_at: self.now + interval_ms,
                                });
                                self.record_journal_fmt(|| {
                                    format!("led-ring:blink:{color}={brightness}:{interval_ms}")
                                });
                                self.write_dbc_led_hw(dev, color, brightness);
                            }
                        }
                        return;
                    }
                }
            }
            log::debug!("led-ring: invalid payload {payload:?}");
            self.record_journal_fmt(|| format!("led-ring: invalid payload {payload:?}"));
            return;
        }
        log::debug!("led-ring: invalid payload {payload:?}");
        self.record_journal_fmt(|| format!("led-ring: invalid payload {payload:?}"));
    }

    fn ring_led_clear(&mut self, dev: &mut dyn VehicleHardware) {
        self.blinker.ring_override = None;
        self.record_journal("led-ring:off");
        if self.blinker.dbc_led_run && self.blinker.blinker != Blinker::Off {
            self.blinker.dbc_led_last = None;
            let brightness = self.dbc_led_brightness();
            self.dbc_led_write(dev, brightness);
        } else {
            self.write_dbc_led_hw(dev, "off", 0);
        }
    }

    pub(super) fn ring_led_tick(&mut self, dev: &mut dyn VehicleHardware) {
        let Some(RingOverride::Blink {
            color,
            brightness,
            interval_ms,
            on,
            next_toggle_at,
        }) = self.blinker.ring_override.as_mut()
        else {
            return;
        };
        *on = !*on;
        let (target_color, target_brightness) = if *on {
            (*color, *brightness)
        } else {
            ("off", 0)
        };
        let interval = *interval_ms;
        *next_toggle_at = self.now + interval;
        self.record_journal_fmt(|| format!("led-ring:{target_color}={target_brightness}"));
        self.write_dbc_led_hw(dev, target_color, target_brightness);
    }
}
