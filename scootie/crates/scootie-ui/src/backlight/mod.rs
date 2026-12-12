//! The DBC panel backlight controller, driven in-process by `scootie-ui`.
//!
//! Runs the 50 ms illuminance → brightness loop and its overrides from the UI
//! timer, using the bus keys `dashboard.brightness` (fallback source and
//! published lux), `dashboard.backlight` (output), `dashboard.backlight-enabled`,
//! and `settings.dashboard.backlight-mode`.

/// One backlight log line on stderr.
#[macro_export]
macro_rules! ui_log {
    ($($t:tt)*) => {
        eprintln!("scootie-ui: backlight: {}", format_args!($($t)*))
    };
}

pub mod bus;
pub mod manager;
pub mod service;

pub use bus::{Bus, F_BACKLIGHT, F_BACKLIGHT_ENABLED, F_BRIGHTNESS, S_BACKLIGHT_MODE};
pub use manager::{Device, Manager, Point, SysfsBacklight};
pub use service::{Service, ServiceConfig, DEFAULT_BACKLIGHT_PATH, DEFAULT_SENSOR_PATH};
