//! Physical input edge handling, synthesized gestures, and button/brake edge publishing.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;

use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::Event;

use super::{on_off, Service};

/// Per-source gesture state.
#[derive(Default)]
pub(super) struct Gesture {
    pub(super) pressed: bool,
    pub(super) long_at: Option<u64>,
    pub(super) hold_at: Option<u64>,
    pub(super) long_fired: bool,
    pub(super) hold_fired: bool,
    /// The most recent tap, still inside the double-tap window.
    pub(super) last_tap_at: Option<u64>,
}

impl Service {
    /// Deliver one physical input edge (the GPIO interrupt the kernel would
    /// have raised).
    pub fn input(
        &mut self,
        line: &str,
        value: bool,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.refresh_clock();
        self.record_journal_fmt(|| format!("input:{line}={}", u8::from(value)));

        // Button topic events and synthesized gestures precede every state
        // gate so the UI's combo matcher sees presses in hop-on too.
        if !matches!(
            line,
            IN_HANDLEBAR_LOCK_SENSOR | IN_SEATBOX_LOCK_SENSOR | IN_KICKSTAND | IN_48V_DETECT
        ) {
            self.gesture_change(line, value, bus);
        }
        if matches!(
            line,
            IN_HORN_BUTTON | IN_SEATBOX_BUTTON | IN_BRAKE_LEFT | IN_BRAKE_RIGHT
        ) {
            self.publish_button_edge(line, value, bus);
        }

        // Hop-on family: publish the level, drop every hardware side effect.
        if matches!(
            self.state,
            VehicleState::HopOn | VehicleState::HopOnLearning
        ) {
            if matches!(line, IN_BLINKER_LEFT | IN_BLINKER_RIGHT) {
                self.publish_button_edge(line, value, bus);
            }
            if line != IN_HANDLEBAR_POSITION {
                self.publish_input_level(line, value, bus);
            }
            return;
        }

        // In standby the physical buttons are inert.
        if self.state == VehicleState::Standby
            && matches!(
                line,
                IN_HORN_BUTTON
                    | IN_SEATBOX_BUTTON
                    | IN_BRAKE_LEFT
                    | IN_BRAKE_RIGHT
                    | IN_BLINKER_LEFT
                    | IN_BLINKER_RIGHT
            )
        {
            self.record_journal("input:ignored-in-standby");
            return;
        }

        match line {
            IN_KICKSTAND => {
                let wire = if value { "down" } else { "up" };
                // Publish kickstand changes only outside stand-by.
                if self.state != VehicleState::Standby {
                    self.record_journal_fmt(|| format!("bus:vehicle.kickstand={wire}"));
                    let _ = bus.state_push(
                        StateKey::Vehicle,
                        &[("kickstand".into(), Val::Text(wire.into()))],
                    );
                }
                self.reset_auto_standby(bus);

                if value {
                    let remaining = self
                        .rtd_entry_ms
                        .filter(|_| self.state == VehicleState::ReadyToDrive)
                        .map(|entry| (entry + self.cfg.park_debounce_ms).saturating_sub(self.now));
                    match remaining {
                        Some(ms) if ms > 0 => {
                            // Defer instead of dropping, so a quick flip is never
                            // lost; re-read the line when the window closes.
                            self.record_journal_fmt(|| format!("timer:park-debounce={ms}"));
                            self.park_debounce_at = Some(self.now + ms);
                        }
                        _ => {
                            self.dispatch(Event::KickstandDown, bus, dev);
                        }
                    }
                } else {
                    if self.safety.lock_close_active {
                        self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
                    }
                    self.cancel_handlebar_lock();
                    self.dispatch(Event::KickstandUp, bus, dev);
                }
            }

            IN_SEATBOX_BUTTON => {
                if value {
                    self.reset_auto_standby(bus);
                    self.dispatch(Event::SeatboxButton, bus, dev);
                }
                self.publish_input_level(line, value, bus);
            }

            IN_BRAKE_LEFT | IN_BRAKE_RIGHT => {
                let (mut l, mut r) = self.brake_states(dev);
                // The event may precede the current kernel snapshot when two
                // edges were queued. Preserve this edge for brake actuation.
                if line == IN_BRAKE_LEFT {
                    l = value;
                } else {
                    r = value;
                }
                if l || r {
                    self.reset_auto_standby(bus);
                }
                // LED cue 4 on the first press, cue 5 when the last one goes.
                // Menu navigation taps skip the on-cue while parked.
                let other_held = if line == IN_BRAKE_LEFT { r } else { l };
                let suppress_on_cue = self.menu_open && self.state == VehicleState::Parked;
                if value && !other_held && !suppress_on_cue {
                    self.cue(dev, CUE_BRAKE_OFF_TO_ON);
                } else if !value && !l && !r {
                    self.cue(dev, CUE_BRAKE_ON_TO_OFF);
                }
                // Engine brake follows the levers in drive, stays engaged
                // everywhere else.
                let engaged = if self.state == VehicleState::ReadyToDrive {
                    l || r
                } else {
                    true
                };
                self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, engaged);
                self.publish_input_level(line, value, bus);

                if l && r {
                    self.dispatch(Event::BrakesPressed, bus, dev);
                } else {
                    self.dispatch(Event::BrakesReleased, bus, dev);
                }
            }

            IN_BLINKER_LEFT | IN_BLINKER_RIGHT => {
                // Active states are parked, drive, waiting-seatbox and every
                // hibernation substate.
                let active = matches!(
                    self.state,
                    VehicleState::Parked
                        | VehicleState::ReadyToDrive
                        | VehicleState::WaitingSeatbox
                        | VehicleState::HibernationInitialHold
                        | VehicleState::HibernationAwaitingConfirm
                        | VehicleState::HibernationSeatbox
                        | VehicleState::HibernationConfirm
                );
                if !active {
                    self.record_journal("input:blinker-ignored");
                    return;
                }
                self.blinker_change(line, value, bus, dev);
            }

            IN_HORN_BUTTON => {
                // The output follows the button only when the mode allows it
                // and an open lid is not resting on it; the level is always
                // published.
                let allowed = self.horn_allowed() && !self.seatbox_blocks_horn(dev);
                self.write_output(dev, OUT_HORN, value && allowed);
                self.publish_input_level(line, value, bus);
            }

            IN_HANDLEBAR_LOCK_SENSOR => {
                self.steering.unlocked = value;
                let wire = if value { "unlocked" } else { "locked" };
                self.record_journal_fmt(|| format!("bus:vehicle.handlebar.lock-sensor={wire}"));
                let _ = bus.state_push(
                    StateKey::Vehicle,
                    &[("handlebar:lock-sensor".into(), Val::Text(wire.into()))],
                );
            }

            IN_HANDLEBAR_POSITION => {
                if self.steering.lock_window_at.is_some() {
                    // While the positioning window is active, handlebar
                    // position triggers a lock attempt without publishing.
                    if value {
                        self.log_info("handlebar: bars reached the detent");
                        self.lock_handlebar_attempt(bus, dev);
                    }
                    return;
                }
                self.publish_input_level(line, value, bus);
                if value
                    && matches!(
                        self.state,
                        VehicleState::Parked | VehicleState::ReadyToDrive
                    )
                {
                    let unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
                    self.steering.unlocked = unlocked;
                    if !unlocked {
                        self.unlock_handlebar(bus, dev);
                    }
                }
            }

            IN_SEATBOX_LOCK_SENSOR => {
                self.publish_input_level(line, value, bus);
                if value {
                    self.dispatch(Event::SeatboxClosed, bus, dev);
                }
            }

            IN_48V_DETECT => self.publish_input_level(line, value, bus),

            _ => {}
        }
    }

    /// Publish a button edge on [`TOPIC_BUTTONS`].
    pub(super) fn publish_button_edge(&mut self, line: &str, value: bool, bus: &mut dyn Bus) {
        let event = match line {
            IN_HORN_BUTTON => format!("horn:{}", on_off(value)),
            IN_SEATBOX_BUTTON => format!("seatbox:{}", on_off(value)),
            IN_BRAKE_LEFT => format!("brake:left:{}", on_off(value)),
            IN_BRAKE_RIGHT => format!("brake:right:{}", on_off(value)),
            IN_BLINKER_LEFT => format!("blinker:left:{}", on_off(value)),
            IN_BLINKER_RIGHT => format!("blinker:right:{}", on_off(value)),
            _ => return,
        };
        self.record_journal_fmt(|| format!("bus:topic:buttons={event}"));
        let _ = bus.topic_publish(TOPIC_BUTTONS, event.as_bytes(), TOPIC_MAX_LEN);
    }

    /// Synthesize press/release/tap/long-tap/hold/double-tap events on
    /// `input-events`.
    fn gesture_change(&mut self, line: &str, pressed: bool, bus: &mut dyn Bus) {
        let name = match line {
            IN_BRAKE_LEFT => "brake:left",
            IN_BRAKE_RIGHT => "brake:right",
            IN_SEATBOX_BUTTON => "seatbox",
            IN_HORN_BUTTON => "horn",
            _ => return,
        };
        let mut was_pressed = false;
        let (mut long_fired, mut hold_fired, mut doubled) = (false, false, false);
        {
            let g = self.gestures.entry(name.to_string()).or_default();
            if pressed {
                g.pressed = true;
                g.long_at = Some(self.now + T_GESTURE_LONG_TAP);
                g.hold_at = Some(self.now + T_GESTURE_HOLD);
                g.long_fired = false;
                g.hold_fired = false;
            } else {
                was_pressed = g.pressed;
                g.pressed = false;
                g.long_at = None;
                g.hold_at = None;
                long_fired = g.long_fired;
                hold_fired = g.hold_fired;
                doubled = g
                    .last_tap_at
                    .map(|at| self.now.saturating_sub(at) <= T_GESTURE_DOUBLE_TAP)
                    .unwrap_or(false);
            }
        }
        if pressed {
            self.emit_gesture(bus, name, "press");
            return;
        }
        if !was_pressed {
            return;
        }
        self.emit_gesture(bus, name, "release");
        if long_fired || hold_fired {
            return;
        }
        self.emit_gesture(bus, name, "tap");
        if doubled {
            if let Some(g) = self.gestures.get_mut(name) {
                g.last_tap_at = None;
            }
            self.emit_gesture(bus, name, "double-tap");
        } else if let Some(g) = self.gestures.get_mut(name) {
            g.last_tap_at = Some(self.now);
        }
    }

    fn emit_gesture(&mut self, bus: &mut dyn Bus, name: &str, gesture: &str) {
        let event = format!("{name}:{gesture}");
        self.record_journal_fmt(|| format!("bus:topic:{TOPIC_INPUT_EVENTS}={event}"));
        let _ = bus.topic_publish(TOPIC_INPUT_EVENTS, event.as_bytes(), TOPIC_MAX_LEN);
    }

    /// Fire the gesture timers due at `due` (long-tap at 800 ms, hold at 3 s).
    pub(super) fn fire_gestures(&mut self, due: u64, bus: &mut dyn Bus) {
        let names: Vec<String> = self
            .gestures
            .iter()
            .filter(|(_, g)| g.long_at == Some(due) || g.hold_at == Some(due))
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            let (long, hold) = {
                let Some(g) = self.gestures.get_mut(&name) else {
                    continue;
                };
                let long = g.long_at == Some(due) && g.pressed;
                if g.long_at == Some(due) {
                    g.long_at = None;
                    if long {
                        g.long_fired = true;
                        // A long press between taps breaks the double-tap window.
                        g.last_tap_at = None;
                    }
                }
                let hold = g.hold_at == Some(due) && g.pressed;
                if g.hold_at == Some(due) {
                    g.hold_at = None;
                    if hold {
                        g.hold_fired = true;
                        g.last_tap_at = None;
                    }
                }
                (long, hold)
            };
            if long {
                self.emit_gesture(bus, &name, "long-tap");
            }
            if hold {
                self.emit_gesture(bus, &name, "hold");
            }
        }
    }

    fn publish_input_level(&mut self, line: &str, value: bool, bus: &mut dyn Bus) {
        let (field, wire) = match line {
            IN_BRAKE_LEFT => ("brake:left", on_off(value)),
            IN_BRAKE_RIGHT => ("brake:right", on_off(value)),
            IN_KICKSTAND => ("kickstand", if value { "down" } else { "up" }),
            IN_SEATBOX_BUTTON => ("seatbox:button", on_off(value)),
            IN_HORN_BUTTON => ("horn:button", on_off(value)),
            IN_SEATBOX_LOCK_SENSOR => ("seatbox:lock", if value { "closed" } else { "open" }),
            IN_HANDLEBAR_POSITION => (
                "handlebar:position",
                if value { "on-place" } else { "off-place" },
            ),
            IN_48V_DETECT => ("main-power", on_off(value)),
            IN_BLINKER_LEFT | IN_BLINKER_RIGHT => {
                let pos = if line == IN_BLINKER_LEFT {
                    "left"
                } else {
                    "right"
                };
                ("blinker:switch", if value { pos } else { "off" })
            }
            _ => return,
        };
        self.record_journal_fmt(|| format!("bus:vehicle.{field}={wire}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(field.to_string(), Val::Text(wire.to_string()))],
        );
    }

    pub(super) fn brake_states(&mut self, dev: &mut dyn VehicleHardware) -> (bool, bool) {
        let l = self.read(dev, IN_BRAKE_LEFT);
        let r = self.read(dev, IN_BRAKE_RIGHT);
        (l, r)
    }

    pub(super) fn publish_brakes(&mut self, bus: &mut dyn Bus, l: bool, r: bool) {
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[
                ("brake:left".into(), Val::Text(on_off(l).into())),
                ("brake:right".into(), Val::Text(on_off(r).into())),
            ],
        );
    }

    /// Replay the brake-on cue if a lever is still held after the dashboard
    /// menu closes.
    pub(super) fn resync_brake_light(&mut self, dev: &mut dyn VehicleHardware) {
        if !matches!(
            self.state,
            VehicleState::Parked | VehicleState::ReadyToDrive
        ) {
            return;
        }
        let (l, r) = self.brake_states(dev);
        if l || r {
            self.cue(dev, CUE_BRAKE_OFF_TO_ON);
        }
    }
}
