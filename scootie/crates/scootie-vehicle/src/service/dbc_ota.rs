//! DBC OTA lifecycle seam: `start-dbc`/`complete-dbc`, two-timeout watchdog,
//! and boot restore of an in-flight DBC update.

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;

use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::Event;

use super::{remove_inhibitors_by_who, Service};

impl Service {
    /// Handle `start-dbc`: latch `vehicle.dbc-updating`, raise the suspend-only
    /// inhibitor so the MDB stays awake, hold the dashboard rail powered, and
    /// arm the watchdog. State-agnostic — the FSM state is not touched.
    pub(super) fn dbc_update_start(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.dbc_ota.updating = true;
        // A fresh update starts with the long timeout until its own heartbeat
        // arrives.
        self.dbc_ota.heartbeat_seen = false;
        self.publish_dbc_updating(bus, true);
        self.record_journal_fmt(|| format!("bus:set:{SET_POWER_INHIBITS}={INHIBIT_DBC_UPDATE}"));
        let _ = bus.set_add(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // Ensure the dashboard is powered on for the duration.
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
        self.arm_dbc_watchdog();
    }

    /// Handle `complete-dbc`: drop the flag, the inhibitors, and the watchdog.
    /// In `stand-by`, dispatches `DbcUpdateComplete` so the FSM transitions to
    /// `shutting-down` for a clean DBC poweroff; anywhere else the dashboard
    /// stays on.
    pub(super) fn dbc_update_complete(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.stop_dbc_watchdog();
        self.dbc_ota.updating = false;
        self.publish_dbc_updating(bus, false);
        self.record_journal_fmt(|| {
            format!("bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_UPDATE}")
        });
        let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // The install-time reboot block belongs to the installer, but it is
        // cleared here once the install is over — whether it succeeded or
        // failed.
        self.record_journal_fmt(|| {
            format!("bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_INSTALL}")
        });
        remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);

        if self.state == VehicleState::Standby {
            self.record_journal("fsm:dbc-update-complete in stand-by");
            self.dispatch(Event::DbcUpdateComplete, bus, dev);
        }
    }

    /// Handle a DBC update watchdog timeout (no `:dbc` OTA activity for the
    /// watchdog window). Clear the flag and both inhibitors, then, if the
    /// vehicle is in `stand-by`, schedule the dashboard cut five seconds out
    /// instead of cutting immediately so the wedged DBC gets the same grace as
    /// a clean shutdown.
    pub(super) fn on_dbc_watchdog_expired(&mut self, bus: &mut dyn Bus) {
        if !self.dbc_ota.updating {
            return;
        }
        self.dbc_ota.updating = false;
        self.publish_dbc_updating(bus, false);
        self.record_journal_fmt(|| {
            format!("bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_UPDATE}")
        });
        let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        self.record_journal_fmt(|| {
            format!("bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_INSTALL}")
        });
        remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);

        if self.should_power_off_after_watchdog(self.state) {
            let at = self.now + T_DASHBOARD_CUT_DELAY;
            self.dbc_ota.dashboard_cut_at = Some(at);
            self.record_journal_fmt(|| format!("timer:dashboard-cut={at}"));
        }
    }

    /// Cut dashboard power after a watchdog timeout only when in `stand-by`.
    /// (Map tiles are local/offline, and rail holds are enforced directly in
    /// [`Service::set_power`], so no extra deferred-power flags apply.)
    fn should_power_off_after_watchdog(&self, state: VehicleState) -> bool {
        state == VehicleState::Standby
    }

    /// Arm or re-arm the DBC update watchdog with the timeout selected by the
    /// current heartbeat knowledge.
    fn arm_dbc_watchdog(&mut self) {
        let deadline = self.now + self.dbc_watchdog_duration();
        self.dbc_ota.watchdog_at = Some(deadline);
        self.record_journal_fmt(|| format!("timer:dbc-watchdog={deadline}"));
    }

    fn stop_dbc_watchdog(&mut self) {
        if self.dbc_ota.watchdog_at.is_some() {
            self.dbc_ota.watchdog_at = None;
            self.record_journal("timer:dbc-watchdog=cancelled");
        }
    }

    /// Return the DBC watchdog timeout: three minutes once a DBC heartbeat has
    /// been seen, fifteen minutes otherwise.
    fn dbc_watchdog_duration(&self) -> u64 {
        if self.dbc_ota.heartbeat_seen {
            T_DBC_HEARTBEAT
        } else {
            T_DBC_WATCHDOG
        }
    }

    /// Record a `:dbc` OTA field update from the `ota` hash watcher: latch
    /// heartbeat knowledge and re-arm the watchdog timer.
    pub(super) fn reset_dbc_watchdog(&mut self, field: &str) {
        if field == OTA_HEARTBEAT_DBC {
            self.dbc_ota.heartbeat_seen = true;
        }
        if self.dbc_ota.watchdog_at.is_some() {
            self.arm_dbc_watchdog();
        }
    }

    /// Restore an in-flight DBC update on boot: if `vehicle.dbc-updating` is
    /// set or `ota.status:dbc` is in-flight, restore the flag, seed heartbeat
    /// knowledge, restart the watchdog, and re-add the suspend-only inhibitor
    /// so `scootie-pm` keeps the MDB awake. Otherwise remove stale inhibitors.
    pub(super) fn restore_dbc_update(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let flag = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|h| field_text(&h, F_DBC_UPDATING))
            .map(|v| v == "true")
            .unwrap_or(false);
        // `ota` is published by `scootie-update` (`ota.status:dbc`,
        // `ota.heartbeat:dbc`, …) and carries the DBC OTA lifecycle state.
        let ota = bus.state_get(StateKey::Ota).ok();
        let status = ota.as_ref().and_then(|h| field_text(h, OTA_STATUS_DBC));
        let in_flight = status
            .as_deref()
            .map(|s| OTA_STATUS_IN_FLIGHT.contains(&s))
            .unwrap_or(false);
        if !flag && !in_flight {
            // Not restoring: clean up any stale lifecycle inhibitor and
            // install-time reboot block so a crash mid-install cannot leave the
            // MDB unable to reboot.
            self.record_journal_fmt(|| {
                format!("bus:set:{SET_POWER_INHIBITS} remove stale {INHIBIT_DBC_UPDATE}")
            });
            let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
            self.record_journal_fmt(|| {
                format!("bus:set:{SET_POWER_INHIBITS} remove stale {INHIBIT_DBC_INSTALL}")
            });
            remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);
            return;
        }
        // Seed the heartbeat-seen flag from the stored heartbeat: the watcher
        // never replays past field values, so without this a restart mid-update
        // would silently fall back to the long timeout.
        self.dbc_ota.heartbeat_seen = ota
            .as_ref()
            .and_then(|h| field_text(h, OTA_HEARTBEAT_DBC))
            .map(|hb| !hb.is_empty())
            .unwrap_or(false);
        self.dbc_ota.updating = true;
        self.log_info(&format!("restore:dbc-updating status={status:?}"));
        self.publish_dbc_updating(bus, true);
        self.record_journal_fmt(|| format!("bus:set:{SET_POWER_INHIBITS}={INHIBIT_DBC_UPDATE}"));
        let _ = bus.set_add(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // Keep the dashboard powered for the restored update.
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
        self.arm_dbc_watchdog();
    }

    fn publish_dbc_updating(&mut self, bus: &mut dyn Bus, updating: bool) {
        let wire = if updating { "true" } else { "false" };
        self.record_journal_fmt(|| format!("bus:vehicle.{F_DBC_UPDATING}={wire}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(F_DBC_UPDATING.to_string(), Val::Text(wire.to_string()))],
        );
    }
}
