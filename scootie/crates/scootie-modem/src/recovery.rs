//! The modem recovery ladder.
//!
//! Four rungs in escalation order: stabilization wait -> ModemManager reset ->
//! USB unbind/bind (`1-1`) -> modem disable/enable. Every rung gives the modem
//! up to [`RECOVERY_WAIT_MS`] to become ready before escalating.
//! [`RecoveryLadder::step`] advances the ladder non-blockingly against the
//! service clock and reports the next wakeup deadline via
//! [`RecoveryLadder::next_deadline`].
//!
//! Success clears the health machine ([`Health::mark_normal`]) and signals the
//! GPS side through a callback. Exhaustion marks it terminal
//! (`recovery-failed-waiting-reboot`) once the five-round cap is spent. A rung
//! that did not run (e.g. reset skipped while the modem is off the bus) is not
//! reported as taken, so its cooldown is not re-armed.

use crate::device::ModemError;
use crate::health::{Health, RECOVERY_WAIT_MS};

/// The physical USB topology path of the modem.
pub const USB_DEVICE: &str = "1-1";
pub const USB_DEVICE_PATH: &str = "/sys/bus/usb/devices/1-1";
pub const USB_UNBIND_PATH: &str = "/sys/bus/usb/drivers/usb/unbind";
pub const USB_BIND_PATH: &str = "/sys/bus/usb/drivers/usb/bind";
/// The module needs this long to disappear and enumerate after a reset.
pub const USB_STEP_MS: u64 = 2_000;
/// Re-enumeration poll interval inside the bind wait.
pub const USB_POLL_MS: u64 = 100;
/// Readiness probe interval during non-blocking recovery waits.
pub const READY_POLL_MS: u64 = 500;
/// Pause between power-off and power-on in the PowerCycle rung.
pub const POWER_CYCLE_PAUSE_MS: u64 = 2_000;

/// The rungs of the ladder, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    /// Wait for an external reset (or a transient absence) to settle.
    Stabilization,
    /// ModemManager D-Bus `Reset`.
    Reset,
    /// USB unbind/bind with re-enumeration.
    UsbRebind,
    /// ModemManager power cycle.
    PowerCycle,
}

impl Rung {
    pub const ALL: [Rung; 4] = [
        Rung::Stabilization,
        Rung::Reset,
        Rung::UsbRebind,
        Rung::PowerCycle,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Rung::Stabilization => "stabilization",
            Rung::Reset => "reset",
            Rung::UsbRebind => "usb-rebind",
            Rung::PowerCycle => "power-cycle",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Rung::Stabilization => 0,
            Rung::Reset => 1,
            Rung::UsbRebind => 2,
            Rung::PowerCycle => 3,
        }
    }
}

/// The ladder's verdict. `Deferred` is "this round failed but the health
/// machine may retry"; `Exhausted` is terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Recovered,
    Exhausted,
    Deferred,
}

impl Outcome {
    pub fn wire(self) -> &'static str {
        match self {
            Outcome::Recovered => "recovered",
            Outcome::Exhausted => "exhausted",
            Outcome::Deferred => "deferred",
        }
    }
}

/// The result of a USB unbind/bind. `NotPresent` is distinct from a failure:
/// the modem is transiently off the bus and will re-enumerate on its own, so
/// the ladder waits instead of escalating straight away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbRebind {
    Rebound,
    NotPresent,
    Failed(ModemError),
}

/// Result of a single non-blocking [`RecoveryLadder::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    InProgress,
    Done(Outcome),
}

/// The hardware seam the ladder drives. The target implementation is composed
/// from ModemManager (reset/power) and sysfs (USB); unit tests script it.
pub trait RecoveryDevice {
    fn find(&mut self) -> bool;
    /// Wait up to `timeout_ms` for the modem to become ready.
    fn wait_ready(&mut self, timeout_ms: u64) -> bool;
    fn reset(&mut self) -> Result<(), ModemError>;
    fn usb_rebind(&mut self) -> UsbRebind;
    fn power_cycle(&mut self) -> Result<(), ModemError>;
    /// True when an external `disable` or `SIGTERM` has preempted recovery.
    fn is_cancelled(&self) -> bool {
        false
    }
    /// Non-blocking single readiness probe; returning `Some` opts into deadline-driven stepping.
    fn probe_ready(&mut self) -> Option<bool> {
        None
    }
    /// Non-blocking USB sysfs presence check for deadline-driven stepping.
    fn usb_exists(&mut self) -> Option<bool> {
        None
    }
    fn usb_unbind(&mut self) -> Result<(), ModemError> {
        Err(ModemError::Unavailable)
    }
    fn usb_bind(&mut self) -> Result<(), ModemError> {
        Err(ModemError::Unavailable)
    }
    fn power_off(&mut self) -> Option<Result<(), ModemError>> {
        None
    }
    fn power_on(&mut self) -> Result<(), ModemError> {
        Err(ModemError::Unavailable)
    }
}

/// A monotonic clock seam for the USB waits.
pub trait Clock {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&mut self, ms: u64);
}

/// The sysfs seam for the USB unbind/bind rung.
pub trait UsbFs {
    fn exists(&self, path: &str) -> bool;
    fn write(&mut self, path: &str, value: &str) -> Result<(), String>;
}

/// USB unbind/bind recovery: unbind, wait 2 s, bind, then poll for the sysfs
/// node to reappear for up to 2 s.
pub struct UsbRecovery<C: Clock, F: UsbFs> {
    clock: C,
    fs: F,
    device: String,
}

impl<C: Clock, F: UsbFs> UsbRecovery<C, F> {
    pub fn new(clock: C, fs: F) -> Self {
        UsbRecovery {
            clock,
            fs,
            device: USB_DEVICE.to_string(),
        }
    }

    pub fn exists(&self) -> bool {
        self.fs.exists(USB_DEVICE_PATH)
    }

    pub fn unbind(&mut self) -> Result<(), ModemError> {
        self.fs
            .write(USB_UNBIND_PATH, &self.device)
            .map_err(|e| ModemError::Io(format!("usb unbind: {e}")))
    }

    pub fn bind(&mut self) -> Result<(), ModemError> {
        self.fs
            .write(USB_BIND_PATH, &self.device)
            .map_err(|e| ModemError::Io(format!("usb bind: {e}")))
    }

    pub fn rebind(&mut self) -> UsbRebind {
        if !self.fs.exists(USB_DEVICE_PATH) {
            return UsbRebind::NotPresent;
        }
        if let Err(e) = self.fs.write(USB_UNBIND_PATH, &self.device) {
            return UsbRebind::Failed(ModemError::Io(format!("usb unbind: {e}")));
        }
        self.clock.sleep_ms(USB_STEP_MS);

        if let Err(e) = self.fs.write(USB_BIND_PATH, &self.device) {
            return UsbRebind::Failed(ModemError::Io(format!("usb bind: {e}")));
        }
        let deadline = self.clock.now_ms() + USB_STEP_MS;
        loop {
            if self.fs.exists(USB_DEVICE_PATH) {
                return UsbRebind::Rebound;
            }
            if self.clock.now_ms() >= deadline {
                return UsbRebind::Failed(ModemError::Io(format!(
                    "usb device {USB_DEVICE} did not re-enumerate within {USB_STEP_MS}ms"
                )));
            }
            self.clock.sleep_ms(USB_POLL_MS);
        }
    }
}

/// Monotonic clock anchored at construction for on-target USB recovery waits
/// (immune to NTP/GPS wall-clock jumps).
pub struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// The real sysfs unbind/bind files.
pub struct Sysfs;

impl UsbFs for Sysfs {
    fn exists(&self, path: &str) -> bool {
        std::path::Path::new(path).exists()
    }

    fn write(&mut self, path: &str, value: &str) -> Result<(), String> {
        std::fs::write(path, value).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    WaitReady {
        rung: Rung,
        deadline_ms: u64,
        next_poll_ms: u64,
    },
    UsbUnboundWait {
        bind_at_ms: u64,
    },
    UsbReenumWait {
        deadline_ms: u64,
        next_poll_ms: u64,
    },
    PowerOffWait {
        power_on_at_ms: u64,
    },
}

/// Deadline-driven recovery ladder.
pub struct RecoveryLadder {
    outcome: Outcome,
    ran: [bool; 4],
    phase: Phase,
    gps_reset: Option<Box<dyn FnMut()>>,
}

impl Default for RecoveryLadder {
    fn default() -> Self {
        RecoveryLadder::new()
    }
}

impl RecoveryLadder {
    pub fn new() -> Self {
        RecoveryLadder {
            outcome: Outcome::Deferred,
            ran: [false; 4],
            phase: Phase::Idle,
            gps_reset: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.phase != Phase::Idle
    }

    pub fn next_deadline(&self) -> Option<u64> {
        match self.phase {
            Phase::Idle => None,
            Phase::WaitReady { next_poll_ms, .. } => Some(next_poll_ms),
            Phase::UsbUnboundWait { bind_at_ms } => Some(bind_at_ms),
            Phase::UsbReenumWait { next_poll_ms, .. } => Some(next_poll_ms),
            Phase::PowerOffWait { power_on_at_ms } => Some(power_on_at_ms),
        }
    }

    /// Abort an in-progress attempt (e.g. on disable or shutdown) without burning an attempt.
    pub fn abort(&mut self, health: &mut Health) {
        if self.phase != Phase::Idle {
            self.phase = Phase::Idle;
            let _ = self.aborted(health);
        }
    }

    /// Advance the recovery ladder non-blockingly at `now_ms`.
    pub fn step(
        &mut self,
        now_ms: u64,
        dev: &mut dyn RecoveryDevice,
        health: &mut Health,
    ) -> StepOutcome {
        if self.phase == Phase::Idle {
            if health.is_terminal() {
                self.outcome = Outcome::Exhausted;
                return StepOutcome::Done(self.outcome);
            }
            if health.is_recovering() {
                self.outcome = Outcome::Deferred;
                return StepOutcome::Done(self.outcome);
            }
            if !health.can_recover() {
                health.mark_recovery_failed();
                self.outcome = Outcome::Exhausted;
                return StepOutcome::Done(self.outcome);
            }
            // Fall back to synchronous `poll` for test doubles that do not implement `probe_ready`.
            let Some(initial_ready) = dev.probe_ready() else {
                return StepOutcome::Done(self.poll(dev, health));
            };
            self.ran = [false; 4];
            health.start_recovery();
            self.ran[Rung::Stabilization.index()] = true;
            let _ = dev.find();
            if dev.is_cancelled() {
                return StepOutcome::Done(self.aborted(health));
            }
            if initial_ready {
                return StepOutcome::Done(self.recovered(health));
            }
            let deadline_ms = now_ms.saturating_add(RECOVERY_WAIT_MS);
            self.phase = Phase::WaitReady {
                rung: Rung::Stabilization,
                deadline_ms,
                next_poll_ms: now_ms.saturating_add(READY_POLL_MS).min(deadline_ms),
            };
            return StepOutcome::InProgress;
        }

        if dev.is_cancelled() {
            self.phase = Phase::Idle;
            return StepOutcome::Done(self.aborted(health));
        }

        match self.phase {
            Phase::Idle => StepOutcome::Done(self.outcome),
            Phase::WaitReady {
                rung,
                deadline_ms,
                next_poll_ms,
            } => {
                if now_ms < next_poll_ms && now_ms < deadline_ms {
                    return StepOutcome::InProgress;
                }
                if dev.probe_ready() == Some(true) {
                    self.phase = Phase::Idle;
                    return StepOutcome::Done(self.recovered(health));
                }
                if dev.is_cancelled() {
                    self.phase = Phase::Idle;
                    return StepOutcome::Done(self.aborted(health));
                }
                if now_ms < deadline_ms {
                    self.phase = Phase::WaitReady {
                        rung,
                        deadline_ms,
                        next_poll_ms: now_ms.saturating_add(READY_POLL_MS).min(deadline_ms),
                    };
                    return StepOutcome::InProgress;
                }
                self.escalate_after(rung, now_ms, dev, health)
            }
            Phase::UsbUnboundWait { bind_at_ms } => {
                if now_ms < bind_at_ms {
                    return StepOutcome::InProgress;
                }
                if dev.usb_bind().is_err() {
                    return self.start_power_cycle(now_ms, dev, health);
                }
                if dev.usb_exists() == Some(true) {
                    return self.begin_wait_ready(Rung::UsbRebind, now_ms, dev, health);
                }
                let deadline_ms = now_ms.saturating_add(USB_STEP_MS);
                self.phase = Phase::UsbReenumWait {
                    deadline_ms,
                    next_poll_ms: now_ms.saturating_add(USB_POLL_MS).min(deadline_ms),
                };
                StepOutcome::InProgress
            }
            Phase::UsbReenumWait {
                deadline_ms,
                next_poll_ms,
            } => {
                if now_ms < next_poll_ms && now_ms < deadline_ms {
                    return StepOutcome::InProgress;
                }
                if dev.usb_exists() == Some(true) {
                    return self.begin_wait_ready(Rung::UsbRebind, now_ms, dev, health);
                }
                if now_ms < deadline_ms {
                    self.phase = Phase::UsbReenumWait {
                        deadline_ms,
                        next_poll_ms: now_ms.saturating_add(USB_POLL_MS).min(deadline_ms),
                    };
                    return StepOutcome::InProgress;
                }
                self.start_power_cycle(now_ms, dev, health)
            }
            Phase::PowerOffWait { power_on_at_ms } => {
                if now_ms < power_on_at_ms {
                    return StepOutcome::InProgress;
                }
                if dev.power_on().is_err() {
                    self.phase = Phase::Idle;
                    return StepOutcome::Done(self.failed(health));
                }
                self.begin_wait_ready(Rung::PowerCycle, now_ms, dev, health)
            }
        }
    }

    fn begin_wait_ready(
        &mut self,
        rung: Rung,
        now_ms: u64,
        dev: &mut dyn RecoveryDevice,
        health: &mut Health,
    ) -> StepOutcome {
        if dev.is_cancelled() {
            self.phase = Phase::Idle;
            return StepOutcome::Done(self.aborted(health));
        }
        if dev.probe_ready() == Some(true) {
            self.phase = Phase::Idle;
            return StepOutcome::Done(self.recovered(health));
        }
        let deadline_ms = now_ms.saturating_add(RECOVERY_WAIT_MS);
        self.phase = Phase::WaitReady {
            rung,
            deadline_ms,
            next_poll_ms: now_ms.saturating_add(READY_POLL_MS).min(deadline_ms),
        };
        StepOutcome::InProgress
    }

    fn escalate_after(
        &mut self,
        rung: Rung,
        now_ms: u64,
        dev: &mut dyn RecoveryDevice,
        health: &mut Health,
    ) -> StepOutcome {
        match rung {
            Rung::Stabilization => {
                if dev.find() {
                    self.ran[Rung::Reset.index()] = true;
                    if dev.reset().is_ok() {
                        return self.begin_wait_ready(Rung::Reset, now_ms, dev, health);
                    }
                    if dev.is_cancelled() {
                        self.phase = Phase::Idle;
                        return StepOutcome::Done(self.aborted(health));
                    }
                }
                self.start_usb_rebind(now_ms, dev, health)
            }
            Rung::Reset => self.start_usb_rebind(now_ms, dev, health),
            Rung::UsbRebind => self.start_power_cycle(now_ms, dev, health),
            Rung::PowerCycle => {
                self.phase = Phase::Idle;
                StepOutcome::Done(self.failed(health))
            }
        }
    }

    fn start_usb_rebind(
        &mut self,
        now_ms: u64,
        dev: &mut dyn RecoveryDevice,
        health: &mut Health,
    ) -> StepOutcome {
        self.ran[Rung::UsbRebind.index()] = true;
        match dev.usb_exists() {
            Some(false) => self.begin_wait_ready(Rung::UsbRebind, now_ms, dev, health),
            Some(true) => {
                if dev.usb_unbind().is_err() {
                    return self.start_power_cycle(now_ms, dev, health);
                }
                self.phase = Phase::UsbUnboundWait {
                    bind_at_ms: now_ms.saturating_add(USB_STEP_MS),
                };
                StepOutcome::InProgress
            }
            None => match dev.usb_rebind() {
                UsbRebind::Rebound | UsbRebind::NotPresent => {
                    self.begin_wait_ready(Rung::UsbRebind, now_ms, dev, health)
                }
                UsbRebind::Failed(_) => self.start_power_cycle(now_ms, dev, health),
            },
        }
    }

    fn start_power_cycle(
        &mut self,
        now_ms: u64,
        dev: &mut dyn RecoveryDevice,
        health: &mut Health,
    ) -> StepOutcome {
        self.ran[Rung::PowerCycle.index()] = true;
        match dev.power_off() {
            Some(Ok(())) => {
                self.phase = Phase::PowerOffWait {
                    power_on_at_ms: now_ms.saturating_add(POWER_CYCLE_PAUSE_MS),
                };
                StepOutcome::InProgress
            }
            Some(Err(_)) => {
                self.phase = Phase::Idle;
                StepOutcome::Done(self.failed(health))
            }
            None => {
                if dev.power_cycle().is_ok() {
                    self.begin_wait_ready(Rung::PowerCycle, now_ms, dev, health)
                } else {
                    self.phase = Phase::Idle;
                    StepOutcome::Done(self.failed(health))
                }
            }
        }
    }

    /// The GPS side to reset after a successful modem recovery.
    pub fn on_gps_reset(&mut self, f: impl FnMut() + 'static) {
        self.gps_reset = Some(Box::new(f));
    }

    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    /// The last rung that actually ran in the most recent attempt.
    pub fn rung_taken(&self) -> Option<Rung> {
        Rung::ALL
            .iter()
            .copied()
            .rev()
            .find(|r| self.ran[r.index()])
    }

    /// Every rung that actually ran in the most recent attempt. Callers arm a
    /// rung's cooldown only for the rungs listed here.
    pub fn rungs_run(&self) -> Vec<Rung> {
        Rung::ALL
            .iter()
            .copied()
            .filter(|r| self.ran[r.index()])
            .collect()
    }

    pub fn rung_ran(&self, rung: Rung) -> bool {
        self.ran[rung.index()]
    }

    /// Run one attempt (or report why it cannot run) on the service tick.
    pub fn poll(&mut self, dev: &mut dyn RecoveryDevice, health: &mut Health) -> Outcome {
        if health.is_terminal() {
            self.outcome = Outcome::Exhausted;
            return self.outcome;
        }
        if health.is_recovering() {
            self.outcome = Outcome::Deferred;
            return self.outcome;
        }
        if !health.can_recover() {
            health.mark_recovery_failed();
            self.outcome = Outcome::Exhausted;
            return self.outcome;
        }

        self.ran = [false; 4];
        health.start_recovery();

        // Rung 1: let a reset already in progress settle on its own.
        self.ran[Rung::Stabilization.index()] = true;
        let _ = dev.find();
        if dev.wait_ready(RECOVERY_WAIT_MS) {
            return self.recovered(health);
        }
        if dev.is_cancelled() {
            return self.aborted(health);
        }

        // Rung 2: ModemManager reset, only if the modem is on the bus.
        if dev.find() {
            self.ran[Rung::Reset.index()] = true;
            if dev.reset().is_ok() && dev.wait_ready(RECOVERY_WAIT_MS) {
                return self.recovered(health);
            }
            if dev.is_cancelled() {
                return self.aborted(health);
            }
        }

        // Rung 3: USB unbind/bind. `NotPresent` means the module is mid-reset
        // and will come back on its own; wait for it before escalating.
        self.ran[Rung::UsbRebind.index()] = true;
        match dev.usb_rebind() {
            UsbRebind::Rebound | UsbRebind::NotPresent => {
                if dev.wait_ready(RECOVERY_WAIT_MS) {
                    return self.recovered(health);
                }
            }
            UsbRebind::Failed(_) => {}
        }
        if dev.is_cancelled() {
            return self.aborted(health);
        }

        // Rung 4: ModemManager power cycle.
        self.ran[Rung::PowerCycle.index()] = true;
        if dev.power_cycle().is_ok() && dev.wait_ready(RECOVERY_WAIT_MS) {
            return self.recovered(health);
        }
        if dev.is_cancelled() {
            return self.aborted(health);
        }

        self.failed(health)
    }

    fn aborted(&mut self, health: &mut Health) -> Outcome {
        // Preempted by disable/stop: do not count the interrupted attempt
        // toward the terminal failure cap.
        health.recovery_attempts = health.recovery_attempts.saturating_sub(1);
        health.finish_recovery_attempt();
        self.outcome = Outcome::Deferred;
        self.outcome
    }

    fn recovered(&mut self, health: &mut Health) -> Outcome {
        health.mark_normal();
        if let Some(gps_reset) = self.gps_reset.as_mut() {
            gps_reset();
        }
        self.outcome = Outcome::Recovered;
        self.outcome
    }

    fn failed(&mut self, health: &mut Health) -> Outcome {
        health.finish_recovery_attempt();
        if !health.can_recover() {
            health.mark_recovery_failed();
            self.outcome = Outcome::Exhausted;
        } else {
            self.outcome = Outcome::Deferred;
        }
        self.outcome
    }
}

#[cfg(test)]
#[path = "../tests/unit/recovery.rs"]
mod tests;
