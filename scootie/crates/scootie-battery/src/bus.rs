//! The state-key handles the battery service reads and writes. Callers pass the
//! shipped `scootie-bus` client directly — there is one implementation, so no
//! trait.

/// The bus set from which `scootie-pm` reconciles suspend blockers. Each
/// battery reader holds a member in this set while an NFC transaction is active.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
/// This service's member prefix in [`SET_POWER_INHIBITS`].
pub const INHIBIT_BATTERY: &str = "scootie-battery";

/// The member reader `index` holds in [`SET_POWER_INHIBITS`]. Each slot has its
/// own member so one reader's release cannot drop the other's protection. pm
/// treats an unknown `:<suffix>` as part of the name, so the member still
/// classifies as a `block` inhibitor.
pub fn inhibitor_member(index: usize) -> String {
    format!("{INHIBIT_BATTERY}:{index}")
}
