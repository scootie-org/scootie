//! The state-key handles and fields the backlight service reads and writes.
//!
//! ## State keys
//!
//! `dashboard` — `brightness` (the fallback illuminance source and the lux the
//! service publishes), `backlight` (its output) and `backlight-enabled`.
//!
//! `settings` — the broker capability carrying `dashboard.backlight-mode`.

use scootie_bus::state_keys_capnp::StateKey;

pub const F_BRIGHTNESS: &str = "brightness";
pub const F_BACKLIGHT: &str = "backlight";
pub const F_BACKLIGHT_ENABLED: &str = "backlight-enabled";
pub const S_BACKLIGHT_MODE: &str = "dashboard.backlight-mode";

/// The two bus operations the service needs. `Client` is the shipped
/// implementation; tests use an in-memory map so the manager and service run
/// without a broker.
pub trait Bus {
    fn get(&mut self, key: StateKey, field: &str) -> Result<Option<String>, String>;
    /// Write `field` and notify the key's subscribers.
    fn set(&mut self, key: StateKey, field: &str, value: &str) -> Result<(), String>;
}

impl Bus for scootie_bus::client::Client {
    fn get(&mut self, key: StateKey, field: &str) -> Result<Option<String>, String> {
        let hash = self.state_get(key)?;
        Ok(hash.get(field).map(|v| v.to_string()))
    }

    fn set(&mut self, key: StateKey, field: &str, value: &str) -> Result<(), String> {
        self.state_push(
            key,
            &[(
                field.to_string(),
                scootie_bus::broker::Val::Text(value.to_string()),
            )],
        )
        .map(|_| ())
        .map_err(Into::into)
    }
}
