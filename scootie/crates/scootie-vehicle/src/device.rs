//! The GPIO/LED/link abstraction the service talks to. The on-target
//! gpiod/PWM/sysfs driver is [`crate::hw::BoardHardware`]; host-side tests
//! drive this trait with a fake hardware backend so the service under test is
//! exercised directly.
//!
//! `/dev/input` reading lives separately in [`crate::hw::input::InputReader`]
//! and pushes edges into [`crate::Service::input`].

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwError {
    /// The line exists but the write/read failed (gpiod busy, i²c NAK).
    LineFailed,
    /// No such line/channel — a wiring/name mistake.
    UnknownChannel,
}

/// Digital + PWM + link surface.
pub trait VehicleHardware {
    /// Mandatory inputs, lights and drive outputs are available.
    fn ready(&self) -> bool {
        true
    }
    /// Read a physical input (`IN_*`); `true` = pressed/closed/down.
    fn read_input(&mut self, line: &str) -> Result<bool, HwError>;
    /// Write a digital output (`OUT_*`).
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError>;
    /// Play PWM LED cue `cue` (`CUE_*`).
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError>;
    /// Play PWM fade `fade` on LED channel `channel` (`scooter:led:fade`
    /// diagnostic path); backends without PWM fades keep the default refusal.
    fn play_fade(&mut self, _channel: u8, _fade: u8) -> Result<(), HwError> {
        Err(HwError::UnknownChannel)
    }
    /// Set the DBC's LP5562 blinker mirror (`color` name, `brightness` 0…255).
    /// Backends without the i²c chip keep the default no-op so the service's
    /// blinker keeps running.
    fn set_dbc_led(&mut self, _color: &str, _brightness: u8) -> Result<(), HwError> {
        Ok(())
    }
    /// Raise/lower the `usb0` recovery link.
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError>;
    /// Re-read every input line from the kernel after a resume so edges masked
    /// during suspend surface. Backends whose inputs are pushed by the caller
    /// have nothing to do.
    fn resync_inputs(&mut self) {}
    /// Turn every PWM LED channel off and leave it inactive. Called from
    /// `Service::stop` on SIGTERM; a backend without PWM keeps the no-op default.
    fn leds_off(&mut self) {}
}
