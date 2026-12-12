//! Per-button gesture detector for handlebar inputs.
//!
//! `scootie-vehicle` publishes raw button edges on the `buttons` topic and the
//! `vehicle` hash (`brake:left`, `brake:right`, `seatbox:button`,
//! `horn:button`); this detector classifies them into tap, long-tap, hold, and
//! double-tap gestures on the UI side, driven by the service clock.
//!
//! Pure: [`Detector::on_change`] and [`Detector::tick`] take the current
//! millisecond timestamp and return any gestures that fired; no timers, no sleeps.

use std::collections::BTreeMap;

/// Duration threshold for a long tap.
pub const LONG_TAP_MS: u64 = 800;
/// Duration threshold for a sustained hold.
pub const HOLD_MS: u64 = 3_000;
/// Maximum interval between taps for a double-tap.
pub const DOUBLE_TAP_MS: u64 = 800;

/// Recognized button gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Press,
    Release,
    Tap,
    LongTap,
    Hold,
    DoubleTap,
}

impl Gesture {
    pub fn wire(self) -> &'static str {
        match self {
            Gesture::Press => "press",
            Gesture::Release => "release",
            Gesture::Tap => "tap",
            Gesture::LongTap => "long-tap",
            Gesture::Hold => "hold",
            Gesture::DoubleTap => "double-tap",
        }
    }
}

/// `<input>:<gesture>`, e.g. `brake:left:double-tap` or `seatbox:long-tap`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub input: String,
    pub gesture: Gesture,
}

impl Event {
    /// Wire format (`name + ":" + gesture`).
    pub fn wire(&self) -> String {
        format!("{}:{}", self.input, self.gesture.wire())
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct State {
    pressed: bool,
    press_ms: u64,
    long_tap_fired: bool,
    hold_fired: bool,
    last_tap_ms: u64,
    last_tap_valid: bool,
}

/// The per-input gesture detector. Deterministic on the injected clock.
#[derive(Default, Clone, Debug)]
pub struct Detector {
    inputs: BTreeMap<String, State>,
    long_tap_ms: u64,
    hold_ms: u64,
    double_tap_ms: u64,
}

impl Detector {
    pub fn new() -> Detector {
        Detector {
            inputs: BTreeMap::new(),
            long_tap_ms: LONG_TAP_MS,
            hold_ms: HOLD_MS,
            double_tap_ms: DOUBLE_TAP_MS,
        }
    }

    /// A level change for `name` (`brake:left`, `seatbox`, …). Emits `press` /
    /// `release` and, on release, `tap` / `double-tap` immediately; the timed
    /// `long-tap` / `hold` come out of [`Detector::tick`].
    pub fn on_change(&mut self, name: &str, pressed: bool, now_ms: u64) -> Vec<Event> {
        let mut out = Vec::new();
        let gs = self.inputs.entry(name.to_string()).or_default();

        if pressed {
            if gs.pressed {
                return out; // already down; gesture detection only reacts to edges
            }
            gs.pressed = true;
            gs.press_ms = now_ms;
            gs.long_tap_fired = false;
            gs.hold_fired = false;
            out.push(ev(name, Gesture::Press));
        } else if gs.pressed {
            gs.pressed = false;
            out.push(ev(name, Gesture::Release));
            if !gs.long_tap_fired && !gs.hold_fired {
                out.push(ev(name, Gesture::Tap));
                if gs.last_tap_valid && now_ms.saturating_sub(gs.last_tap_ms) <= self.double_tap_ms
                {
                    gs.last_tap_valid = false;
                    out.push(ev(name, Gesture::DoubleTap));
                } else {
                    gs.last_tap_ms = now_ms;
                    gs.last_tap_valid = true;
                }
            }
        }
        out
    }

    /// The earliest instant a held input needs a timed gesture at, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        self.inputs
            .values()
            .filter(|gs| gs.pressed)
            .flat_map(|gs| {
                let long = (!gs.long_tap_fired).then_some(gs.press_ms + self.long_tap_ms);
                let hold = (!gs.hold_fired).then_some(gs.press_ms + self.hold_ms);
                long.into_iter().chain(hold)
            })
            .min()
    }

    /// Fire every timed gesture whose deadline has arrived at `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Event> {
        let mut out = Vec::new();
        for (name, gs) in self.inputs.iter_mut() {
            if !gs.pressed {
                continue;
            }
            if !gs.long_tap_fired && now_ms >= gs.press_ms + self.long_tap_ms {
                gs.long_tap_fired = true;
                gs.last_tap_valid = false; // a long press between taps breaks the window
                out.push(ev(name, Gesture::LongTap));
            }
            if !gs.hold_fired && now_ms >= gs.press_ms + self.hold_ms {
                gs.hold_fired = true;
                gs.last_tap_valid = false;
                out.push(ev(name, Gesture::Hold));
            }
        }
        out
    }
}

fn ev(input: &str, gesture: Gesture) -> Event {
    Event {
        input: input.to_string(),
        gesture,
    }
}

#[cfg(test)]
#[path = "../tests/unit/input.rs"]
mod tests;
