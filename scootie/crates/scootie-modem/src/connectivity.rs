//! Connectivity classification with transition hysteresis.
//!
//! A decisive state (disabled / no-sim / failed) commits on first sight,
//! `connected` requires 60 s of stability, and dropping out of `connected`
//! requires 3 min, so a tunnel or garage gap does not tear down GPS mode and a
//! brief registration dip does not hide the icon.

/// The committed connectivity state consumed by the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnState {
    Unknown,
    Connected,
    Disconnected,
    Disabled,
    NoSim,
    Denied,
    Failed,
}

impl ConnState {
    pub fn wire(self) -> &'static str {
        match self {
            ConnState::Unknown => "",
            ConnState::Connected => "connected",
            ConnState::Disconnected => "disconnected",
            ConnState::Disabled => "disabled",
            ConnState::NoSim => "no-sim",
            ConnState::Denied => "denied",
            ConnState::Failed => "failed",
        }
    }
}

/// Transition debounce windows, in ms.
pub const ONLINE_DEBOUNCE_MS: u64 = 60_000;
pub const OFFLINE_DEBOUNCE_MS: u64 = 3 * 60_000;
pub const DENIED_DEBOUNCE_MS: u64 = 60_000;

/// The raw inputs folded into a committed state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inputs {
    /// Snapshot status: connected/disconnected/off/no-modem.
    pub modem_status: String,
    /// present/missing/inactive/locked/unknown.
    pub sim_state: String,
    /// home/roaming/denied/failed/unknown.
    pub registration: String,
    /// The modem is intentionally enabled (false ⇒ powered off by command).
    pub enabled: bool,
    /// The health machine is terminal: the modem is broken.
    pub hard_failed: bool,
}

/// Debounces transitions. `now` is the service clock (ms), never wall time.
#[derive(Clone, Debug)]
pub struct Classifier {
    committed: ConnState,
    pending: ConnState,
    pending_since: u64,
}

impl Default for Classifier {
    fn default() -> Self {
        Classifier::new()
    }
}

impl Classifier {
    pub fn new() -> Classifier {
        Classifier {
            committed: ConnState::Unknown,
            pending: ConnState::Unknown,
            pending_since: 0,
        }
    }

    pub fn committed(&self) -> ConnState {
        self.committed
    }

    pub fn is_connected(&self) -> bool {
        self.committed == ConnState::Connected
    }

    /// The service calls this when it powers the modem off out-of-band: the
    /// monitor loop does not run while disabled, so without it the classifier
    /// would keep its pre-disable value and mis-report on resume.
    pub fn force(&mut self, s: ConnState, now: u64) {
        self.committed = s;
        self.pending = s;
        self.pending_since = now;
    }

    /// Fold the latest raw inputs in and return the committed state.
    pub fn classify(&mut self, in_: &Inputs, now: u64) -> ConnState {
        let raw = raw_state(in_);

        // Startup must not leave consumers at unknown for a full debounce window.
        if self.committed == ConnState::Unknown {
            self.committed = raw;
            self.pending = raw;
            self.pending_since = now;
            return self.committed;
        }

        if raw != self.pending {
            self.pending = raw;
            self.pending_since = now;
        }

        if raw == self.committed {
            return self.committed;
        }

        // A zero delay commits immediately: pending_since == now ⇒ elapsed == 0.
        if now.saturating_sub(self.pending_since) >= commit_delay(self.committed, raw) {
            self.committed = raw;
        }
        self.committed
    }
}

fn raw_state(in_: &Inputs) -> ConnState {
    if !in_.enabled {
        return ConnState::Disabled;
    }
    if in_.hard_failed {
        return ConnState::Failed;
    }
    if in_.sim_state == "missing" || in_.sim_state == "inactive" {
        return ConnState::NoSim;
    }
    if in_.registration == "denied" || in_.registration == "failed" {
        return ConnState::Denied;
    }
    if in_.modem_status == "connected" {
        return ConnState::Connected;
    }
    ConnState::Disconnected
}

/// How long the candidate `to` must persist before it replaces `from`.
fn commit_delay(from: ConnState, to: ConnState) -> u64 {
    match to {
        // Stable, deterministic inputs (command / SIM presence / health machine).
        ConnState::Disabled | ConnState::NoSim | ConnState::Failed => 0,
        // Registration can dip during handovers; ride it out before hiding.
        ConnState::Denied => DENIED_DEBOUNCE_MS,
        ConnState::Connected => ONLINE_DEBOUNCE_MS,
        ConnState::Disconnected => {
            if from == ConnState::Connected {
                // Absorb tunnel/garage coverage gaps.
                OFFLINE_DEBOUNCE_MS
            } else {
                // Coming from a hidden/unknown state: show the icon promptly.
                0
            }
        }
        ConnState::Unknown => 0,
    }
}
