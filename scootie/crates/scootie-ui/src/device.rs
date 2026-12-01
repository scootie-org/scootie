//! The display side of the device facade — the same shape as `scootie-battery`'s
//! `NfcDevice`: the service is written against this trait, the harness scripts
//! it, and the on-target driver (Slint's `linuxkms` window) is the second impl
//! and is owned by the hardware bring-up, not by this crate.
//!
//! Only the four things the UI *does to* the panel are here. There is no
//! "render the scene" call: what the scene looks like is the Slint component
//! tree under `ui/`, and it cannot be asserted off-hardware (no GPU).

/// A display failure. Mirrors `scootie-battery`'s `NfcError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayError(pub String);

impl std::fmt::Display for DisplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DisplayError {}

/// What the UI does to the panel.
pub trait Display {
    /// BOT-05: the first dashboard frame is on screen (the cluster; no UI splash).
    fn first_frame(&mut self) -> Result<(), DisplayError>;
    /// BOT-04: `forceBlackout` — the display is turned off.
    fn blackout(&mut self) -> Result<(), DisplayError>;
    /// `dashboard.backlight-enabled` — the panel backlight (hop-on lock screen).
    fn backlight(&mut self, on: bool) -> Result<(), DisplayError>;
}
