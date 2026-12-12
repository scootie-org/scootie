//! Fault codes, their mapping, and the debounce that commits them.
//!
//! An unrecognised code is reported under its own raw number rather than
//! swallowed, and a committed fault needs 500 ms of stability while a clear
//! needs 5 s of continuous [`FAULT_NONE`].

use std::borrow::Cow;

/// A fault code. Matches a CAN-reported code, or the raw number for a code with
/// no entry in the table.
pub type Fault = u32;

pub const FAULT_NONE: Fault = 0;
pub const FAULT_BATTERY_OVER_VOLTAGE: Fault = 1;
pub const FAULT_BATTERY_UNDER_VOLTAGE: Fault = 2;
pub const FAULT_MOTOR_SHORT_CIRCUIT: Fault = 3;
pub const FAULT_MOTOR_STALLED: Fault = 4;
pub const FAULT_HALL_SENSOR_ABNORMAL: Fault = 5;
pub const FAULT_MOSFET_CHECK_ERROR: Fault = 6;
pub const FAULT_MOTOR_OPEN_CIRCUIT: Fault = 7;
pub const FAULT_POWER_ON_SELF_CHECK_ERROR: Fault = 10;
pub const FAULT_OVER_TEMPERATURE: Fault = 11;
pub const FAULT_THROTTLE_ABNORMAL: Fault = 12;
pub const FAULT_MOTOR_TEMP_PROTECTION: Fault = 13;
pub const FAULT_THROTTLE_ACTIVE_AT_POWER_UP: Fault = 14;
pub const FAULT_INTERNAL_15V_ABNORMAL: Fault = 16;
/// Synthetic E20: raised by the comm-lost watchdog when the ECU should be
/// powered but has gone silent. Not a CAN-reported code.
pub const FAULT_ECU_COMM_LOST: Fault = 20;

/// A fault's presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultCfg {
    pub description: Cow<'static, str>,
    /// A code with no entry in the table; the caller logs these once so gaps
    /// surface from the field instead of being reported as a healthy vehicle.
    pub unknown: bool,
}

/// Resolve a raw ECU fault code to a fault and its configuration.
///
/// An unrecognised code is **not** treated as "no fault": the [`FAULT_NONE`]
/// branch deletes the fault set and clears whatever was raised, so a controller
/// reporting something we had never seen would be announced as healthy.
pub fn map_fault(code: u32) -> (Fault, FaultCfg) {
    if code == 0 {
        return (
            FAULT_NONE,
            FaultCfg {
                description: Cow::Borrowed(""),
                unknown: false,
            },
        );
    }
    if let Some((f, cfg)) = known(code) {
        return (f, cfg);
    }
    (
        code,
        FaultCfg {
            description: Cow::Owned(format!("Unknown ECU fault code {code}")),
            unknown: true,
        },
    )
}

fn known(code: u32) -> Option<(Fault, FaultCfg)> {
    let cfg = |description: &'static str| FaultCfg {
        description: Cow::Borrowed(description),
        unknown: false,
    };
    let (fault, cfg) = match code {
        0x01 => (FAULT_BATTERY_OVER_VOLTAGE, cfg("Battery over-voltage")),
        0x02 => (FAULT_BATTERY_UNDER_VOLTAGE, cfg("Battery under-voltage")),
        0x03 => (FAULT_MOTOR_SHORT_CIRCUIT, cfg("Motor short-circuit")),
        0x04 => (FAULT_MOTOR_STALLED, cfg("Motor stalled")),
        0x05 => (FAULT_HALL_SENSOR_ABNORMAL, cfg("Hall sensor abnormal")),
        0x06 => (FAULT_MOSFET_CHECK_ERROR, cfg("MOSFET check error")),
        0x07 => (FAULT_MOTOR_OPEN_CIRCUIT, cfg("Motor open-circuit")),
        0x0A => (
            FAULT_POWER_ON_SELF_CHECK_ERROR,
            cfg("Power-on self-check error"),
        ),
        0x0B => (FAULT_OVER_TEMPERATURE, cfg("Over-temperature")),
        0x0C => (FAULT_THROTTLE_ABNORMAL, cfg("Throttle abnormal")),
        0x0D => (
            FAULT_MOTOR_TEMP_PROTECTION,
            cfg("Motor temperature protection"),
        ),
        0x0E => (
            FAULT_THROTTLE_ACTIVE_AT_POWER_UP,
            cfg("Throttle active at power up"),
        ),
        0x10 => (FAULT_INTERNAL_15V_ABNORMAL, cfg("Internal 15V abnormal")),
        20 => (FAULT_ECU_COMM_LOST, cfg("ECU communication lost")),
        _ => return None,
    };
    Some((fault, cfg))
}

/// Fault commit / clear debounce intervals.
pub const UPDATE_DELAY_MS: u64 = 500;
pub const CLEAR_DELAY_MS: u64 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiagEvent {
    Committed(Fault),
    Cleared,
}

/// Tracks the active fault with hysteresis: a new fault commits after
/// [`UPDATE_DELAY_MS`] of stability, a clear after [`CLEAR_DELAY_MS`] of
/// continuous [`FAULT_NONE`].
#[derive(Clone, Debug, Default)]
pub struct Diagnostics {
    current: Fault,
    pending: Fault,
    update_at: Option<u64>,
    clear_at: Option<u64>,
}

impl Diagnostics {
    pub fn new() -> Diagnostics {
        Diagnostics::default()
    }

    pub fn current(&self) -> Fault {
        self.current
    }

    /// The next debounce edge, if one is armed (idle-loop deadline).
    pub fn next_deadline(&self) -> Option<u64> {
        self.update_at.into_iter().chain(self.clear_at).min()
    }

    /// Supply the latest raw ECU fault code. Debounce is transition-driven:
    /// another report of the same pending state must not restart its timer and
    /// starve a commit or clear indefinitely.
    pub fn update(&mut self, code: u32, now: u64) {
        let (fault, _) = map_fault(code);
        if fault == self.pending {
            return;
        }
        self.pending = fault;
        self.update_at = None;
        self.clear_at = None;

        // Returning to the committed state only cancels the opposite transition.
        if fault == self.current {
            return;
        }
        if fault == FAULT_NONE {
            self.clear_at = Some(now + CLEAR_DELAY_MS);
        } else {
            self.update_at = Some(now + UPDATE_DELAY_MS);
        }
    }

    /// Drop the active fault and any pending debounce. The
    /// comm-lost watchdog owns the fault surface while it is active, so a
    /// commit or clear scheduled before the episode must not fire during it.
    pub fn reset(&mut self) {
        self.current = FAULT_NONE;
        self.pending = FAULT_NONE;
        self.update_at = None;
        self.clear_at = None;
    }

    /// Fire the transition whose stability window has elapsed by `now`. At most
    /// one fires: the pending fault is either set or clear, never both.
    pub fn tick(&mut self, now: u64) -> Option<DiagEvent> {
        if let Some(at) = self.update_at {
            if now >= at {
                self.update_at = None;
                if self.pending != FAULT_NONE && self.pending != self.current {
                    self.current = self.pending;
                    return Some(DiagEvent::Committed(self.pending));
                }
            }
        }
        if let Some(at) = self.clear_at {
            if now >= at {
                self.clear_at = None;
                if self.pending == FAULT_NONE && self.current != FAULT_NONE {
                    self.current = FAULT_NONE;
                    return Some(DiagEvent::Cleared);
                }
            }
        }
        None
    }
}
