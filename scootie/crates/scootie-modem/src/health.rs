//! The modem health machine.
//!
//! A bounded recovery ladder: at most [`MAX_RECOVERY_ATTEMPTS`] sequential
//! recovery rounds, then a terminal state. Every transitional state is
//! published as `internet:modem-health`.

pub mod probe;

pub const MAX_RECOVERY_ATTEMPTS: i32 = 5;
pub const RECOVERY_WAIT_MS: u64 = 60_000;

pub const STATE_NORMAL: &str = "normal";
pub const STATE_RECOVERING: &str = "recovering";
pub const STATE_RECOVERY_FAILED_WAIT: &str = "recovery-failed-waiting-reboot";

#[derive(Clone, Debug)]
pub struct Health {
    pub recovery_attempts: i32,
    pub state: String,
}

impl Default for Health {
    fn default() -> Self {
        Health::new()
    }
}

impl Health {
    pub fn new() -> Health {
        Health {
            recovery_attempts: 0,
            state: STATE_NORMAL.to_string(),
        }
    }

    pub fn start_recovery(&mut self) {
        self.state = STATE_RECOVERING.to_string();
        self.recovery_attempts += 1;
    }

    /// Clears sequential recovery failures after any successful round.
    pub fn mark_normal(&mut self) {
        self.state = STATE_NORMAL.to_string();
        self.recovery_attempts = 0;
    }

    pub fn finish_recovery_attempt(&mut self) -> bool {
        if self.state != STATE_RECOVERING {
            return false;
        }
        self.state = STATE_NORMAL.to_string();
        true
    }

    pub fn mark_recovery_failed(&mut self) {
        self.state = STATE_RECOVERY_FAILED_WAIT.to_string();
    }

    pub fn is_recovering(&self) -> bool {
        self.state == STATE_RECOVERING
    }

    pub fn is_terminal(&self) -> bool {
        self.state == STATE_RECOVERY_FAILED_WAIT
    }

    pub fn can_recover(&self) -> bool {
        self.recovery_attempts < MAX_RECOVERY_ATTEMPTS
    }
}

#[cfg(test)]
#[path = "../tests/unit/health.rs"]
mod tests;
