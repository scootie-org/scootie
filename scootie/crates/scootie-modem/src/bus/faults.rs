//! Modem fault set.
//!
//! Raises fault codes in the `internet` fault group (`1` recovery failed, `2`
//! modem unavailable, `3` GPS unavailable, `4` DNS unavailable) with
//! human-readable trigger text as the description. The observable set on the
//! bus is `internet:fault` and each real transition appends to `events:faults`.
//!
//! The broker owns change detection: a raise of an already-present code (or a
//! clear of an absent one) writes nothing and emits nothing. These helpers
//! return that changed flag unchanged and are therefore idempotent; a broker
//! failure is reported as "not changed" so a retry re-raises the fault.
//!
//! The description travels in the raise request; the broker's `events:faults`
//! payload itself is `+/- code group`, so consumers see the transition, not the
//! text.

use crate::bus::Bus;

/// Fault group; the broker derives the set name `internet:fault`.
pub const GROUP: &str = "internet";

/// Modem recovery exhausted all attempts.
pub const CODE_RECOVERY_FAILED: &str = "1";
/// Modem is unavailable.
pub const CODE_MODEM_UNAVAILABLE: &str = "2";
/// GPS receiver or daemon is unavailable.
pub const CODE_GPS_UNAVAILABLE: &str = "3";
/// The modem link is up but its resolver could not be installed.
pub const CODE_DNS_UNAVAILABLE: &str = "4";

/// Description for a recovery that exhausted its attempts.
pub const DESC_RECOVERY_FAILED: &str = "Modem recovery failed";

/// Trigger text for an unavailable modem.
pub fn modem_unavailable(reason: &str) -> String {
    format!("Modem unavailable: {reason}")
}

/// Trigger text for an unavailable GPS.
pub fn gps_unavailable(reason: &str) -> String {
    format!("GPS unavailable: {reason}")
}

/// Trigger text for a resolver that could not be written.
pub fn dns_unavailable(reason: &str) -> String {
    format!("DNS unavailable: {reason}")
}

/// Raise `code` (one of the `CODE_*` constants) and log `desc` on a new transition.
/// Returns the broker's changed flag: `false` when the fault was already
/// present or the broker call failed.
pub fn raise(bus: &mut dyn Bus, code: &str, desc: &str) -> bool {
    match bus.fault_raise(GROUP, code) {
        Ok(changed) => {
            if changed && !desc.is_empty() {
                log::warn!("fault raised {GROUP}/{code}: {desc}");
            }
            changed
        }
        Err(e) => {
            log::warn!("fault raise {GROUP}/{code} failed: {e}");
            false
        }
    }
}

/// Clear `code`. Returns the broker's changed flag: `false` when the fault was
/// not present or the broker call failed.
pub fn clear(bus: &mut dyn Bus, code: &str) -> bool {
    match bus.fault_clear(GROUP, code) {
        Ok(changed) => changed,
        Err(e) => {
            log::warn!("fault clear {GROUP}/{code} failed: {e}");
            false
        }
    }
}
