//! The modem recovery ladder.
//!
//! Four rungs in escalation order: stabilization wait → ModemManager reset →
//! USB unbind/bind (`1-1`) → modem disable/enable. Every rung gives the modem
//! up to [`RECOVERY_WAIT_MS`] to become ready before the next, more destructive
//! rung runs. The service tick calls [`RecoveryLadder::poll`]; the ladder never
//! sleeps on the wall clock — waits are expressed in milliseconds so a virtual
//! clock can drive them in tests.
//!
//! Success clears the health machine ([`Health::mark_normal`]) and signals the
//! GPS side through a callback (the GPS module owns the GPS reset). Exhaustion
//! marks it terminal (`recovery-failed-waiting-reboot`) once the five-round cap
//! is spent. A rung that did not run (e.g. the reset is skipped while the modem
//! is off the bus) is not reported as taken, so its cooldown is not re-armed.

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

/// The recovery ladder. One [`poll`](RecoveryLadder::poll) runs one attempt;
/// the service calls it from the monitor tick on a health failure.
pub struct RecoveryLadder {
    outcome: Outcome,
    ran: [bool; 4],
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
            gps_reset: None,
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
