//! The state-key handles and wire names the modem service reads and writes.
//! Callers pass the shipped `scootie-bus` client directly — there is one
//! implementation, so no trait.
//!
//! ## State keys
//!
//! `internet` — the service's own hash: `status`, `modem-state`,
//! `connectivity`, `modem-health`, `reachability`, `link-layer`, `ip-address`,
//! `access-tech`, `signal-quality`, `sim-imei`/`sim-imsi`/`sim-iccid`.
//!
//! `modem` — `power-state`, `sim-state`, `sim-lock`, `pin-action`, `apn-action`,
//! `operator-name`/`operator-code`, `is-roaming`, `registration`,
//! `registration-fail`, `error-state`.
//!
//! `settings` — the broker's settings capability: `cellular.*`.
//!
//! `vehicle` — the service enables the modem in the online vehicle states.
//!
//! `gps` — written by [`crate::gps::GpsService::publish`] every monitor tick:
//! `state`/`fix`/`active`/`connected`, `snr`, the DOP and error figures, the
//! satellite counts and the last known position.
//!
//! `clock` — written only when a GPS `chronyc settime` succeeds: `source`
//! (`gps`), `synced-at` (the accepted fix time) and `updated`.
//!
//! `sms` — convenience hash: send state, the last sent/received message, and
//! the unread count.

/// The modem fault set: codes `1` recovery failed, `2` modem unavailable,
/// `3` gps unavailable, `4` dns unavailable in group `internet`.
pub mod faults;

/// Hash fields on `internet`.
pub const F_STATUS: &str = "status";
pub const F_MODEM_STATE: &str = "modem-state";
pub const F_CONNECTIVITY: &str = "connectivity";
pub const F_MODEM_HEALTH: &str = "modem-health";
pub const F_REACHABILITY: &str = "reachability";
pub const F_LINK_LAYER: &str = "link-layer";

/// Hash fields on `modem`.
pub const F_POWER_STATE: &str = "power-state";
pub const F_SIM_STATE: &str = "sim-state";
pub const F_SIM_LOCK: &str = "sim-lock";
pub const F_PIN_ACTION: &str = "pin-action";
pub const F_APN_ACTION: &str = "apn-action";
/// Effective modem profile APN; credentials are never published here.
pub const F_APN: &str = "apn";
/// Distinguishes an explicitly empty (operator-default) profile from a failed read.
pub const F_APN_KNOWN: &str = "apn-known";
pub const F_REGISTRATION: &str = "registration";
pub const F_ERROR_STATE: &str = "error-state";

/// Hash fields on `sms`.
pub const F_SMS_STATE: &str = "state";
pub const F_SMS_LAST_SENT_TO: &str = "last-sent-to";
pub const F_SMS_LAST_SENT_AT: &str = "last-sent-at";
pub const F_SMS_LAST_RECEIVED_FROM: &str = "last-received-from";
pub const F_SMS_LAST_RECEIVED_TEXT: &str = "last-received-text";
pub const F_SMS_LAST_RECEIVED_AT: &str = "last-received-at";
pub const F_SMS_UNREAD_COUNT: &str = "unread-count";

/// The command queue power-manager pushes `disable` onto.
pub const Q_MODEM: &str = "scooter:modem";
/// The outbound-SMS command queue.
pub const Q_SMS: &str = "scooter:sms";

/// The bounded SMS streams. Key names are data, so they stay free-form.
pub const T_SMS_RECEIVED: &str = "sms:received";
pub const T_SMS_SENT: &str = "sms:sent";
pub const SMS_STREAM_MAX_LEN: u32 = 100;

/// The bus **set** the service holds while the modem is powered, so
/// power-manager does not suspend/hibernate mid-data-session.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
pub const INHIBIT_MODEM: &str = "scootie-modem";

/// Settings the service reads (`settings.capnp`).
pub const S_APN: &str = "cellular.apn";
pub const S_AUTH: &str = "cellular.auth";
pub const S_PASSWORD: &str = "cellular.password";
pub const S_SIM_PIN: &str = "cellular.sim-pin";
pub const S_USERNAME: &str = "cellular.username";

/// Vehicle states in which the modem is powered.
pub const MODEM_ONLINE_STATES: &[&str] = &["parked", "ready-to-drive"];
