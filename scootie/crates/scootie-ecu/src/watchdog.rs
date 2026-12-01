//! The comm-lost watchdog: decides whether a powered, booted ECU that has gone
//! silent is in trouble, and publishes synthetic fault E20 for it.
//!
//! Ported from `ecu-service/watchdog.go`. The Go struct owns one goroutine, a
//! mutex and a clock; here it is a pure, clock-injected state machine: the owner
//! reports the ECU's liveness snapshot with [`CommLostWatcher::observe`], calls
//! [`CommLostWatcher::evaluate_at`] on the 500 ms tick, sends the probe when
//! [`CommLostWatcher::take_probe_request`] says one is due, and is told whether
//! E20 should be active from the return value.
//!
//! Silence is not failure: two bounded status requests distinguish a controller
//! that had a bad moment from one that is gone. A transport failure (BUS-OFF,
//! a missing receive socket) is attributed directly and skips the probes,
//! because no reply can arrive over a link that is down.

/// The check runs at 2 Hz (`watchdog.go:11`).
pub const COMM_LOST_TICK_MS: u64 = 500;
/// Silence longer than this makes the ECU a candidate (`watchdog.go:12`).
pub const COMM_LOST_RAISE_AFTER_MS: u64 = 3_000;
/// The first status request waits for this much silence (`watchdog.go:13`).
pub const COMM_LOST_PROBE_AFTER_MS: u64 = 1_000;
/// How long a status request has to be answered (`watchdog.go:14`).
pub const COMM_LOST_PROBE_WAIT_MS: u64 = 1_500;
/// Cooldown between status requests (`watchdog.go:15`).
pub const COMM_LOST_PROBE_INTERVAL_MS: u64 = 3_000;
/// Sustained traffic that counts as recovery (`watchdog.go:16`).
pub const COMM_LOST_RECOVERY_MS: u64 = 1_000;
/// Suppresses E20 while the controller boots (`watchdog.go:43`).
pub const COMM_LOST_POWER_ON_GRACE_MS: u64 = 8_000;

/// Bound on the log buffer: a transition storm is bounded, newest wins.
const EVENT_CAP: usize = 64;

/// One log line the watchdog would write. The owner is the sink: this module
/// never prints, so the decision is testable without a journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchdogEvent {
    /// Powered, silent past the raise threshold, and stationary. Diagnostic
    /// only: the fault is still raised (`watchdog.go:241-251`).
    SilentAtRest { frame_age_ms: u64 },
    SilentAtRestEnded,
    /// A status request is being sent (`attempt` of at most two).
    Probe { attempt: u8, frame_age_ms: u64 },
    /// Traffic resumed inside the recovery window; confirm it with a probe.
    RecoveryProbe,
    /// The ECU is unreachable for a transport reason, or stopped answering.
    Unavailable { cause: String },
    Raised { cause: String },
    /// Cleared because the ECU was powered off, which is not a recovery.
    ClearedPowerOff,
    Cleared { frame_age_ms: u64 },
}

/// The comm-lost state machine (`CommLostWatcher`).
#[derive(Clone, Debug, Default)]
pub struct CommLostWatcher {
    published: bool,
    prev_powered: bool,
    probe_at: Option<u64>,
    probe_frame: Option<u64>,
    probe_attempts: u8,
    failed: bool,
    recovery_since: Option<u64>,
    recovery_probe_at: Option<u64>,
    recovery_last_frame: Option<u64>,
    failure_cause: Option<String>,
    silent_at_rest: bool,

    // Inputs the owner refreshes before each evaluation.
    last_frame_ms: Option<u64>,
    power_on_ms: Option<u64>,
    speed: u16,
    transport_cause: Option<String>,

    // Outputs of the latest evaluation.
    probe_requested: bool,
    events: Vec<WatchdogEvent>,
}

impl CommLostWatcher {
    pub fn new() -> CommLostWatcher {
        CommLostWatcher::default()
    }

    /// Graceful stop: drop the pending probe deadlines so a shutdown cannot
    /// leave one armed. Any published E20 fault is left in place on the bus.
    pub fn stop(&mut self) {
        self.probe_at = None;
        self.recovery_probe_at = None;
        self.probe_requested = false;
    }

    /// Report the ECU's liveness snapshot. Called every tick from the same
    /// read-only accessors the power gate uses, so the watchdog never sees a
    /// value the decoder did not derive from a recognised frame.
    pub fn observe(&mut self, last_frame_ms: Option<u64>, power_on_ms: Option<u64>, speed: u16) {
        self.last_frame_ms = last_frame_ms;
        self.power_on_ms = power_on_ms;
        self.speed = speed;
    }

    /// The transport-level cause of frame starvation for this tick, or `None`.
    pub fn set_transport_cause(&mut self, cause: Option<&str>) {
        self.transport_cause = cause.map(str::to_string);
    }

    /// Decide whether E20 should be active at `now`. `powered` is
    /// `PowerState::On`; `Unknown` (before the first vehicle read) and `Off` are
    /// both unmonitored.
    pub fn evaluate_at(&mut self, now: u64, powered: bool) -> bool {
        if powered != self.prev_powered {
            // A power edge starts a new episode with nothing carried over.
            self.reset_episode();
        }
        self.prev_powered = powered;

        let in_grace = self
            .power_on_ms
            .is_some_and(|edge| now.saturating_sub(edge) < COMM_LOST_POWER_ON_GRACE_MS);
        // Measure staleness from the more recent of {last frame, power-on
        // edge}, so a timestamp carried over from a previous power cycle does
        // not trip the check the instant the grace window expires.
        let mut frame_age = match self.last_frame_ms {
            Some(last) => now.saturating_sub(last),
            None => u64::MAX,
        };
        if let Some(edge) = self.power_on_ms {
            frame_age = frame_age.min(now.saturating_sub(edge));
        }

        // A frame since the last probe is an answer, so the attempts reset —
        // but only outside an episode; recovery has its own confirmation.
        if !self.failed && self.last_frame_ms > self.probe_frame {
            self.probe_attempts = 0;
        }

        let stale = frame_age > COMM_LOST_RAISE_AFTER_MS;
        let silent = stale && powered && !in_grace;
        // Cached speed classifies the diagnostic log only, not liveness: the
        // watcher raises E20 at a standstill too.
        self.note_silent_at_rest(silent && self.speed == 0, frame_age);

        let raised = self.decide(now, powered, in_grace, frame_age, silent);
        self.settle(raised, powered, frame_age);
        raised
    }

    fn decide(&mut self, now: u64, powered: bool, in_grace: bool, frame_age: u64, silent: bool) -> bool {
        if !powered || in_grace {
            return false;
        }
        // A transport failure is attributed directly and takes precedence over
        // probing: a probe cannot be answered over a link that is down.
        if let Some(cause) = self.transport_cause.clone().filter(|c| !c.is_empty()) {
            self.failed = true;
            self.recovery_since = None;
            self.set_failure_cause(cause);
            return true;
        }
        if self.failed {
            // Confirm recovery with sustained traffic or a reply to a separate
            // probe (`watchdog.go:184-208`).
            if self.recovery_probe_at.is_some() && self.last_frame_ms > self.recovery_probe_at {
                self.reset_episode();
                return false;
            }
            if frame_age <= COMM_LOST_RECOVERY_MS {
                let gap = match (self.last_frame_ms, self.recovery_last_frame) {
                    (Some(last), Some(prev)) => last.saturating_sub(prev),
                    (Some(_), None) => u64::MAX,
                    _ => 0,
                };
                if self.recovery_since.is_none() || gap > COMM_LOST_RECOVERY_MS {
                    self.recovery_since = self.last_frame_ms;
                } else if let (Some(since), Some(last)) = (self.recovery_since, self.last_frame_ms) {
                    if last.saturating_sub(since) >= COMM_LOST_RECOVERY_MS {
                        self.reset_episode();
                        return false;
                    }
                }
            }
            self.recovery_last_frame = self.last_frame_ms;
            if let Some(since) = self.recovery_since {
                if now.saturating_sub(since)
                    > COMM_LOST_PROBE_INTERVAL_MS + COMM_LOST_PROBE_WAIT_MS
                {
                    // The confirmation window lapsed: give up on this attempt.
                    self.recovery_since = None;
                    self.recovery_probe_at = None;
                } else if self.recovery_probe_at.is_none()
                    && self
                        .probe_at
                        .is_none_or(|at| now.saturating_sub(at) >= COMM_LOST_PROBE_INTERVAL_MS)
                {
                    self.probe_at = Some(now);
                    self.recovery_probe_at = Some(now);
                    self.push_event(WatchdogEvent::RecoveryProbe);
                    self.probe_requested = true;
                }
            }
            return true;
        }
        // At most two attempts per silence, including failed sends. The
        // cooldown survives replies and power edges; sending never establishes
        // liveness.
        if frame_age >= COMM_LOST_PROBE_AFTER_MS
            && self.probe_attempts < 2
            && self
                .probe_at
                .is_none_or(|at| now.saturating_sub(at) >= COMM_LOST_PROBE_INTERVAL_MS)
        {
            self.probe_at = Some(now);
            self.probe_frame = self.last_frame_ms;
            self.probe_attempts += 1;
            self.push_event(WatchdogEvent::Probe {
                attempt: self.probe_attempts,
                frame_age_ms: frame_age,
            });
            self.probe_requested = true;
        }
        if silent
            && self.probe_attempts == 2
            && self
                .probe_at
                .is_some_and(|at| now.saturating_sub(at) >= COMM_LOST_PROBE_WAIT_MS)
        {
            self.failed = true;
            self.set_failure_cause("no ECU response after two status requests".to_string());
        }
        self.failed
    }

    /// Edge the raise/clear log line. A clear on the power-off edge is not a
    /// recovery; calling it one understates how long an episode lasted
    /// (`watchdog.go:119-131`).
    fn settle(&mut self, raised: bool, powered: bool, frame_age: u64) {
        match (raised, self.published) {
            (true, false) => {
                self.published = true;
                let cause = self.failure_cause.clone().unwrap_or_default();
                self.push_event(WatchdogEvent::Raised { cause });
            }
            (false, true) => {
                self.published = false;
                if !powered {
                    self.push_event(WatchdogEvent::ClearedPowerOff);
                } else {
                    self.push_event(WatchdogEvent::Cleared { frame_age_ms: frame_age });
                }
            }
            _ => {}
        }
    }

    fn reset_episode(&mut self) {
        self.probe_attempts = 0;
        self.failed = false;
        self.recovery_since = None;
        self.recovery_probe_at = None;
        self.failure_cause = None;
    }

    fn set_failure_cause(&mut self, cause: String) {
        if self.failure_cause.as_deref() != Some(cause.as_str()) {
            self.failure_cause = Some(cause.clone());
            self.push_event(WatchdogEvent::Unavailable { cause });
        }
    }

    // noteSilentAtRest records stationary silence independently of probe
    // results. The condition persists, so the line edges rather than repeating.
    fn note_silent_at_rest(&mut self, silent: bool, frame_age: u64) {
        match (silent, self.silent_at_rest) {
            (true, false) => {
                self.silent_at_rest = true;
                self.push_event(WatchdogEvent::SilentAtRest { frame_age_ms: frame_age });
            }
            (false, true) => {
                self.silent_at_rest = false;
                self.push_event(WatchdogEvent::SilentAtRestEnded);
            }
            _ => {}
        }
    }

    fn push_event(&mut self, event: WatchdogEvent) {
        if self.events.len() == EVENT_CAP {
            self.events.remove(0);
        }
        self.events.push(event);
    }

    // -------------------------------------------------------------- accessors

    /// Whether E20 is currently published for the active episode.
    pub fn active(&self) -> bool {
        self.published
    }

    /// Why the current episode was raised, if one is active or was raised.
    pub fn failure_cause(&self) -> Option<&str> {
        self.failure_cause.as_deref()
    }

    /// Status requests sent (attempted) during the current silence.
    pub fn probe_attempts(&self) -> u8 {
        self.probe_attempts
    }

    /// Whether the at-rest diagnostic is currently recorded.
    pub fn silent_at_rest(&self) -> bool {
        self.silent_at_rest
    }

    /// Take the pending status request, if this evaluation produced one. The
    /// caller sends it through the ECU's gated transmit path, so a dropped
    /// probe never refreshes liveness.
    pub fn take_probe_request(&mut self) -> bool {
        std::mem::take(&mut self.probe_requested)
    }

    /// Take the log lines produced so far (the caller is the sink).
    pub fn drain_events(&mut self) -> Vec<WatchdogEvent> {
        std::mem::take(&mut self.events)
    }
}
