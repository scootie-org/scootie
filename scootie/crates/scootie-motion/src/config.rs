//! Runtime configuration for [`crate::Service`].

/// Configuration options for the motion service. The applet CLI itself only
/// accepts `--socket`; hardware parameters (`--i2c-bus`, `--evdev-keycode`,
/// `--polling-rate`, `--evdev-device`) use fixed target defaults, and logging
/// is owned by `scootie-log`.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// Sensor polling rate in Hz (default 10); drives `motion:sensors` when streaming is enabled.
    pub polling_rate_hz: u32,
    /// The gpio-keys device carrying the BMX055 INT line.
    /// `None` (empty) = poller-only, the graceful fallback.
    pub evdev_device: Option<String>,
    /// Enable `motion:sensors` and `motion:heading` publishing when awake and non-idle.
    pub streaming_enabled: bool,
}

impl Default for ServiceConfig {
    fn default() -> ServiceConfig {
        ServiceConfig {
            polling_rate_hz: 10,
            evdev_device: None,
            streaming_enabled: false,
        }
    }
}
