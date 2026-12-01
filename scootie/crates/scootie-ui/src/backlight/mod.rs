//! The DBC panel backlight, folded into the UI process (task-21).
//!
//! The former `scootie-backlight` service and the UI are both DBC-only and own
//! the same panel, so the 50 ms illuminance → brightness loop and its overrides
//! live here and are driven from the UI binary's timer. The bus contract is
//! unchanged: `dashboard.brightness` (fallback source and published lux),
//! `dashboard.backlight` (the output), `dashboard.backlight-enabled` and
//! `settings.dashboard.backlight-mode`.

/// One backlight log line on the UI's stderr (the UI binary uses `eprintln!`;
/// the former service used `log`, and this keeps its messages visible).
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
