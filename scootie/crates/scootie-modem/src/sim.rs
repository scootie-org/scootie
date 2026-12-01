//! SIM PIN reconciliation.
//!
//! At most one ModemManager SIM action per cycle, gated so the service can never push
//! the SIM into PUK lock by itself: it refuses to attempt below
//! [`MIN_RETRIES_BEFORE_ATTEMPT`] retries and never retries a wrong PIN within
//! the same run. The outcome is published verbatim as `modem:pin-action`.

use crate::device::{ModemDevice, ModemError};

/// Require at least the standard fresh retry count, so one failure blocks
/// retries.
pub const MIN_RETRIES_BEFORE_ATTEMPT: u32 = 3;

/// The result of one [`SimManager::reconcile`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Unconfigured,
    Ok,
    Unlocked,
    LockEnabled,
    WrongPin,
    LowRetriesBail,
    PukRequired,
    Error,
}

impl Outcome {
    pub fn wire(self) -> &'static str {
        match self {
            Outcome::Unconfigured => "unconfigured",
            Outcome::Ok => "ok",
            Outcome::Unlocked => "unlocked",
            Outcome::LockEnabled => "lock-enabled",
            Outcome::WrongPin => "wrong-pin",
            Outcome::LowRetriesBail => "low-retries-bail",
            Outcome::PukRequired => "puk-required",
            Outcome::Error => "error",
        }
    }
}

/// The per-cycle SIM snapshot the manager needs.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub lock_status: String,
    pub lock_status_known: bool,
    pub pin_lock_enabled: bool,
    pub pin_lock_known: bool,
    pub unlock_retries: u32,
    pub configured_pin: String,
}

/// Remembers failed attempts for the process lifetime; the hardware retry count
/// stays authoritative across restarts.
#[derive(Clone, Debug, Default)]
pub struct SimManager {
    tried_this_run: bool,
}

impl SimManager {
    pub fn new() -> SimManager {
        SimManager {
            tried_this_run: false,
        }
    }

    /// Perform at most one action and return its outcome.
    pub fn reconcile(&mut self, dev: &mut dyn ModemDevice, in_: &Input) -> Outcome {
        if in_.configured_pin.is_empty() {
            return Outcome::Unconfigured;
        }

        match in_.lock_status.as_str() {
            "sim-puk" | "sim-puk2" => return Outcome::PukRequired,
            // PIN2 doesn't block data; whatever sim-pin's enabled state is, we
            // don't touch it via the PIN2 path.
            "sim-pin2" => return Outcome::Ok,
            _ => {}
        }

        match in_.lock_status.as_str() {
            "sim-pin" => self.act_unlock(dev, in_),
            "" => {
                if !in_.lock_status_known || !in_.pin_lock_known {
                    return Outcome::Error;
                }
                if in_.pin_lock_enabled {
                    Outcome::Ok
                } else {
                    self.act_enable_lock(dev, in_)
                }
            }
            // Other lock reasons (ph-sim-pin etc.) are out of scope.
            _ => Outcome::Ok,
        }
    }

    fn act_unlock(&mut self, dev: &mut dyn ModemDevice, in_: &Input) -> Outcome {
        if self.tried_this_run {
            return Outcome::WrongPin;
        }
        if in_.unlock_retries < MIN_RETRIES_BEFORE_ATTEMPT {
            return Outcome::LowRetriesBail;
        }
        match dev.send_pin(&in_.configured_pin) {
            Ok(()) => Outcome::Unlocked,
            Err(ModemError::Puk) => Outcome::PukRequired,
            Err(ModemError::WrongPin) => {
                self.tried_this_run = true;
                Outcome::WrongPin
            }
            Err(_) => Outcome::Error,
        }
    }

    fn act_enable_lock(&mut self, dev: &mut dyn ModemDevice, in_: &Input) -> Outcome {
        if self.tried_this_run {
            return Outcome::WrongPin;
        }
        if in_.unlock_retries < MIN_RETRIES_BEFORE_ATTEMPT {
            return Outcome::LowRetriesBail;
        }
        match dev.enable_pin_lock(&in_.configured_pin) {
            Ok(()) => Outcome::LockEnabled,
            Err(ModemError::Puk) => Outcome::PukRequired,
            Err(ModemError::WrongPin) => {
                self.tried_this_run = true;
                Outcome::WrongPin
            }
            Err(_) => Outcome::Error,
        }
    }
}
