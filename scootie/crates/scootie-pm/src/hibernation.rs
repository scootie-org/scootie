//! The idle hibernation timer and the cron-based scheduled hibernation.
//!
//! Both are driven explicitly via [`Timer::poll`] and [`Scheduler::tick`] on a
//! caller-supplied clock, so timers, fire deferral, time-sync gating and
//! clock-jump handling can be exercised deterministically without sleeping.

use crate::cron::{Cron, TimeZone};

/// Floor enforced on any non-zero hibernation timer value: a stray 30 s cannot
/// hibernate the scooter the moment it parks. Setting 0 still disables the
/// timer.
pub const MIN_TIMER_SECONDS: u64 = 300;

/// The idle hibernation timer. Fires once per arming while the vehicle stays
/// outside `ready-to-drive`.
pub struct Timer {
    duration_ms: u64,
    enabled: bool,
    active: bool,
    last_activate_ms: u64,
    due: Option<u64>,
    fired: bool,
}

impl Timer {
    /// `default_ms` is the configured default; a non-zero value below the floor
    /// is clamped up.
    pub fn new(default_ms: u64) -> Timer {
        let duration_ms = clamp_timer_ms(default_ms);
        Timer {
            duration_ms,
            enabled: duration_ms > 0,
            active: false,
            last_activate_ms: 0,
            due: None,
            fired: false,
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// The armed deadline, if any (idle-loop deadline).
    pub fn due(&self) -> Option<u64> {
        if self.active {
            self.due
        } else {
            None
        }
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Apply the `pm.hibernation-timer` setting in seconds: negative values are
    /// ignored, 0 disables, and non-zero values below the floor clamp up.
    pub fn set_value(&mut self, seconds: i64, now_ms: u64) {
        if seconds < 0 {
            return;
        }
        let ms = clamp_timer_ms((seconds as u64) * 1000);
        self.duration_ms = ms;
        if seconds == 0 {
            self.enabled = false;
            self.due = None;
            return;
        }
        let was_enabled = self.enabled;
        self.enabled = true;
        if self.active {
            if was_enabled {
                let elapsed = now_ms.saturating_sub(self.last_activate_ms);
                if self.duration_ms > elapsed {
                    self.start(self.duration_ms - elapsed, now_ms);
                } else {
                    // Already past: fire now.
                    self.due = Some(now_ms);
                    self.fired = false;
                }
            } else {
                self.start(self.duration_ms, now_ms);
            }
        }
    }

    /// Start on standby entry, stop on every standby exit.
    pub fn reset(&mut self, activate: bool, now_ms: u64) {
        if !self.enabled {
            self.active = activate;
            return;
        }
        if activate {
            self.last_activate_ms = now_ms;
            self.start(self.duration_ms, now_ms);
        } else if self.active {
            self.due = None;
        }
        self.active = activate;
    }

    fn start(&mut self, remaining_ms: u64, now_ms: u64) {
        self.due = Some(now_ms + remaining_ms);
        self.fired = false;
    }

    /// True exactly once when the armed timer expires.
    pub fn poll(&mut self, now_ms: u64) -> bool {
        if !self.active || !self.enabled || self.fired {
            return false;
        }
        match self.due {
            Some(due) if now_ms >= due => {
                self.fired = true;
                self.due = None;
                true
            }
            _ => false,
        }
    }
}

fn clamp_timer_ms(ms: u64) -> u64 {
    if ms > 0 && ms < MIN_TIMER_SECONDS * 1000 {
        MIN_TIMER_SECONDS * 1000
    } else {
        ms
    }
}

/// Minimum gap between two consecutive cron occurrences; a schedule that fires
/// more often cannot be told apart from a hibernate/wake loop across poweroffs.
pub const MIN_SCHEDULE_INTERVAL_MS: i64 = 15 * 60_000;
/// Minimum gap between two dispatched fires in one process.
pub const FIRE_COOLDOWN_MS: i64 = 15 * 60_000;
/// Wall/monotonic divergence that counts as a clock step.
pub const WALL_JUMP_THRESHOLD_MS: i64 = 60_000;
/// How far back `catch_up_missed` looks for a missed occurrence.
pub const CATCHUP_WINDOW_MS: i64 = 48 * 3_600_000;

/// The scheduled-hibernation engine, driven explicitly via [`Scheduler::tick`].
pub struct Scheduler {
    cron_expr: String,
    cron: Option<Cron>,
    tz: TimeZone,
    duration_ms: i64,
    enabled: bool,
    time_synced: bool,
    vehicle_standby: bool,
    pending_wake: Option<i64>,
    last_fired: Option<i64>,
    suppress_until_mono: Option<u64>,
    started_wall: i64,
    started_mono: u64,
    last_wall: i64,
    last_mono: u64,
    next_fire: Option<i64>,
    max_seconds: u32,
    /// Platform clock guard validity; false until the service anchors it on
    /// accepted time-sync evidence. Private so no caller can bypass the gate.
    clock_valid: bool,
}

impl Scheduler {
    pub fn new(max_seconds: u32) -> Scheduler {
        Self::new_in(max_seconds, TimeZone::Local)
    }

    pub fn new_in(max_seconds: u32, tz: TimeZone) -> Scheduler {
        Scheduler {
            cron_expr: String::new(),
            cron: None,
            tz,
            duration_ms: 0,
            enabled: false,
            time_synced: false,
            vehicle_standby: false,
            pending_wake: None,
            last_fired: None,
            suppress_until_mono: None,
            started_wall: 0,
            started_mono: 0,
            last_wall: 0,
            last_mono: 0,
            next_fire: None,
            max_seconds,
            clock_valid: false,
        }
    }

    /// Anchor the wall and monotonic clocks at start.
    pub fn start(&mut self, now_wall: i64, now_mono: u64) {
        self.started_wall = now_wall;
        self.started_mono = now_mono;
        self.last_wall = now_wall;
        self.last_mono = now_mono;
        self.rebuild(now_wall);
    }

    pub fn set_max_seconds(&mut self, max_seconds: u32) {
        self.max_seconds = max_seconds;
    }

    pub fn set_enabled(&mut self, enabled: bool, now_wall: i64) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.rebuild(now_wall);
    }

    pub fn set_cron(&mut self, expr: &str, now_wall: i64) {
        let _ = self.try_set_cron(expr, now_wall);
    }

    pub fn try_set_cron(&mut self, expr: &str, now_wall: i64) -> Result<(), String> {
        if expr == self.cron_expr {
            return Ok(());
        }
        if !expr.is_empty() {
            let c = Cron::parse(expr).map_err(|e| e.to_string())?;
            validate_schedule(&c, now_wall)?;
            self.cron = Some(c);
        } else {
            self.cron = None;
        }
        self.cron_expr = expr.to_string();
        self.rebuild(now_wall);
        Ok(())
    }

    pub fn set_duration_ms(&mut self, ms: i64) {
        self.duration_ms = ms;
    }

    /// Latch: while false no cron fires are dispatched. The first `true`
    /// rebuilds the schedule against the corrected clock, drops a pending wake
    /// now in the past, and honors an occurrence missed while the gate was shut.
    pub fn set_time_synced(&mut self, synced: bool, now_wall: i64, now_mono: u64) -> Option<u32> {
        if !synced || self.time_synced {
            return None;
        }
        self.time_synced = true;
        self.rebuild(now_wall);
        if let Some(p) = self.pending_wake {
            if now_wall > p {
                self.pending_wake = None;
            }
        }
        self.catch_up_missed(now_wall, now_mono)
    }

    /// Hold off scheduled fires for `d` of process uptime (after a scheduled
    /// wake, so a frequent schedule cannot loop).
    pub fn suppress_for(&mut self, d_ms: u64, now_mono: u64) {
        self.suppress_until_mono = Some(now_mono + d_ms);
    }

    /// Set the platform clock guard validity: every fire and dispatch is
    /// suppressed while false.
    pub fn set_clock_valid(&mut self, valid: bool) {
        self.clock_valid = valid;
    }

    pub fn set_vehicle_standby(&mut self, standby: bool) {
        self.vehicle_standby = standby;
    }

    /// Standby entry dispatch: only `stand-by` counts; `parked` defers like
    /// ready-to-drive.
    pub fn on_vehicle_state(&mut self, state: &str, now_wall: i64) -> Option<u32> {
        let standby = state == "stand-by" || state == "standby";
        let prev = self.vehicle_standby;
        self.vehicle_standby = standby;

        if !standby || prev == standby {
            return None;
        }
        let pending = self.pending_wake?;
        if !self.enabled || !self.time_synced {
            self.pending_wake = None;
            return None;
        }
        if !self.clock_valid {
            // Retain; dispatch_pending retries after a correction.
            return None;
        }
        self.pending_wake = None;
        let secs = pending_wake_seconds(pending, now_wall, self.max_seconds);
        if secs == 0 {
            return None;
        }
        Some(secs)
    }

    /// Advance the engine: detect a wall-clock jump, fire the cron occurrence if
    /// due, then dispatch any retained pending wake. Returns the wake seconds the
    /// caller must arm when a fire is dispatched.
    pub fn tick(&mut self, now_wall: i64, now_mono: u64) -> Option<u32> {
        let jump = self.check_clock_jump(now_wall, now_mono);
        if jump > WALL_JUMP_THRESHOLD_MS {
            if let Some(secs) = self.catch_up_missed(now_wall, now_mono) {
                return Some(secs);
            }
            if let Some(secs) = self.dispatch_pending(now_wall) {
                return Some(secs);
            }
        }
        if self.cron_due(now_wall) {
            return self.fire(now_wall, now_mono);
        }
        None
    }

    fn cron_due(&mut self, now_wall: i64) -> bool {
        if !self.enabled || !self.time_synced || self.duration_ms <= 0 || !self.clock_valid {
            return false;
        }
        let Some(nf) = self.next_fire else {
            return false;
        };
        if now_wall < nf {
            return false;
        }
        // Recompute the next occurrence so a re-tick does not re-fire.
        self.next_fire = self
            .cron
            .as_ref()
            .and_then(|c| c.next_after_in(nf, self.tz));
        true
    }

    fn fire(&mut self, now_wall: i64, now_mono: u64) -> Option<u32> {
        if !self.enabled || !self.time_synced || self.duration_ms <= 0 || !self.clock_valid {
            return None;
        }
        if let Some(u) = self.suppress_until_mono {
            if now_mono < u {
                return None;
            }
        }
        if let Some(last) = self.last_fired {
            if now_wall - last < FIRE_COOLDOWN_MS {
                return None;
            }
        }
        self.last_fired = Some(now_wall);
        let target = now_wall + self.duration_ms;
        if self.vehicle_standby {
            self.pending_wake = None;
            let secs = (self.duration_ms / 1000) as u64;
            let secs = secs.max(1);
            let secs = if self.max_seconds > 0 {
                secs.min(self.max_seconds as u64)
            } else {
                secs
            };
            Some(secs as u32)
        } else {
            self.pending_wake = Some(target);
            None
        }
    }

    fn dispatch_pending(&mut self, now_wall: i64) -> Option<u32> {
        if !self.enabled || !self.time_synced || !self.vehicle_standby || !self.clock_valid {
            return None;
        }
        let pending = self.pending_wake?;
        self.pending_wake = None;
        let secs = pending_wake_seconds(pending, now_wall, self.max_seconds);
        if secs == 0 {
            return None;
        }
        Some(secs)
    }

    fn check_clock_jump(&mut self, now_wall: i64, now_mono: u64) -> i64 {
        let jump = (now_wall - self.last_wall) - (now_mono as i64 - self.last_mono as i64);
        self.last_wall = now_wall;
        self.last_mono = now_mono;
        if (-WALL_JUMP_THRESHOLD_MS..=WALL_JUMP_THRESHOLD_MS).contains(&jump) {
            return jump;
        }
        self.rebuild(now_wall);
        if let Some(p) = self.pending_wake {
            if now_wall > p {
                self.pending_wake = None;
            }
        }
        jump
    }

    fn catch_up_missed(&mut self, now_wall: i64, now_mono: u64) -> Option<u32> {
        if !self.enabled || !self.time_synced || self.duration_ms <= 0 || !self.clock_valid {
            return None;
        }
        if let Some(u) = self.suppress_until_mono {
            if now_mono < u {
                return None;
            }
        }
        let cron = self.cron.as_ref()?;
        let prev = cron.previous_before_in(now_wall, CATCHUP_WINDOW_MS, self.tz)?;
        if prev <= self.started_wall {
            return None;
        }
        if let Some(last) = self.last_fired {
            if prev <= last {
                return None;
            }
        }
        let target = prev + self.duration_ms;
        if target <= now_wall {
            return None;
        }
        if self.vehicle_standby {
            let secs = pending_wake_seconds(target, now_wall, self.max_seconds);
            if secs == 0 {
                return None;
            }
            self.last_fired = Some(now_wall);
            self.pending_wake = None;
            Some(secs)
        } else {
            self.pending_wake = Some(target);
            None
        }
    }

    fn rebuild(&mut self, now_wall: i64) {
        self.next_fire = if self.enabled {
            self.cron
                .as_ref()
                .and_then(|c| c.next_after_in(now_wall, self.tz))
        } else {
            None
        };
    }

    /// Test/introspection: the retained deferred wake target (wall ms).
    pub fn pending_wake(&self) -> Option<i64> {
        self.pending_wake
    }

    /// Next scheduled fire instant (wall epoch ms) when scheduled hibernation
    /// is enabled, time-synced, clock-valid, and has a positive duration.
    pub fn next_fire_wall_ms(&self) -> Option<i64> {
        if !self.enabled || !self.time_synced || self.duration_ms <= 0 || !self.clock_valid {
            return None;
        }
        self.next_fire
    }
}

/// Reject a schedule whose consecutive occurrences are closer than the minimum
/// gap, checked over a bounded sample of upcoming occurrences.
fn validate_schedule(c: &Cron, now_wall: i64) -> Result<(), String> {
    let mut prev = match c.next_after(now_wall) {
        Some(p) => p,
        None => return Ok(()),
    };
    for _ in 0..1000 {
        let Some(next) = c.next_after(prev) else {
            break;
        };
        if next - prev < MIN_SCHEDULE_INTERVAL_MS {
            return Err(format!(
                "consecutive occurrences are only {} ms apart",
                next - prev
            ));
        }
        prev = next;
    }
    Ok(())
}

/// Seconds until `target`, clamped to `cap`; 0 when already past, at least 1
/// when sub-second remaining.
fn pending_wake_seconds(target: i64, now_wall: i64, cap: u32) -> u32 {
    if target <= now_wall {
        return 0;
    }
    let secs = ((target - now_wall) / 1000) as u64;
    if cap > 0 && secs > cap as u64 {
        return cap;
    }
    if secs == 0 {
        1
    } else {
        secs as u32
    }
}

#[cfg(test)]
#[path = "../tests/unit/hibernation.rs"]
mod tests;
