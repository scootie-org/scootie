//! The platform seam the power manager needs and cannot get from the bus: the
//! system power call (the kernel suspend state and the s6-linux-init halt/reboot
//! commands), the cpufreq governor, the tty wakeup lines and the `/data`
//! scheduled-hibernate marker.
//!
//! A scenario drives the **scripted stub**; the on-target driver is
//! [`crate::platform::Platform`]. The rule the seam keeps: the
//! *service is never mocked* — we stub the platform, not the unit under test.

/// A system power command. `Suspend` returns once the system has gone down and
/// resumed; poweroff/reboot return once init accepts the shutdown request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerCmd {
    Suspend,
    PowerOff,
    Reboot,
}

impl PowerCmd {
    pub fn wire(self) -> &'static str {
        match self {
            PowerCmd::Suspend => "suspend",
            PowerCmd::PowerOff => "poweroff",
            PowerCmd::Reboot => "reboot",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// The halt/reboot request failed, returned nonzero, or timed out.
    Command(String),
    /// A `/sys` or `/data` read/write failed.
    Io(String),
}

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlatformError::Command(e) => write!(f, "power command: {e}"),
            PlatformError::Io(e) => write!(f, "platform i/o: {e}"),
        }
    }
}

/// The platform surface. `power` is the system call: for `Suspend` it blocks
/// until resume and yields the wakeup IRQ (`/sys/power/pm_wakeup_irq`), so the
/// caller reads a fresh wake reason rather than a stale one.
pub trait PmDevice {
    fn power(&mut self, cmd: PowerCmd) -> Result<Option<String>, PlatformError>;
    fn set_governor(&mut self, governor: &str) -> Result<(), PlatformError>;
    fn enable_wakeup(&mut self, tty: &str) -> Result<(), PlatformError>;
    fn write_marker(&mut self, path: &str) -> Result<(), PlatformError>;
    /// True when the marker was present; the marker is removed either way.
    fn take_marker(&mut self, path: &str) -> Result<bool, PlatformError>;
    /// Program `/sys/class/rtc/rtc0/wakealarm` to wake from RAM suspend after
    /// `delta_secs` seconds (or clear any armed alarm when `None`).
    fn set_rtc_wakealarm(&mut self, _delta_secs: Option<u64>) -> Result<(), PlatformError> {
        Ok(())
    }
    /// Dynamically resolve the kernel Linux virq number for `snvs-rtc-lp`.
    /// Returning `None` falls back to `ServiceConfig::rtc_wakeup_irq`.
    fn rtc_wakeup_irq(&self) -> Option<String> {
        None
    }
}
