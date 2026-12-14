//! MDB-side DBC OTA orchestration: preflight assessment, dashboard wake/watch,
//! stale-status cleanup on dashboard power-off, and persistent DBC state cache.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;

use super::helpers::{is_version_newer, validate_release_tag};
use super::Service;
use crate::bus::{
    field, update_queue, Bus, CMD_DASHBOARD_OFF, CMD_DASHBOARD_ON, F_STATE_ORIGIN, F_STATUS,
    F_UPDATE_VERSION, Q_HARDWARE,
};
use crate::config::{infer_channel_from_version, Channel, Component};
use crate::dbcstate::{self, DbcSnapshot};
use crate::device::{ReleaseIndex, UpdateTransport};
use crate::status::{
    Reporter, DBC_PREFLIGHT_AVAILABLE, DBC_PREFLIGHT_NO_RELEASE, DBC_PREFLIGHT_UNKNOWN,
    DBC_PREFLIGHT_UP_TO_DATE, STATE_ORIGIN_CACHED,
};

/// Maximum wait after waking the DBC for it to begin an update before powering
/// the dashboard back off in `stand-by`.
pub const DBC_ACTIVITY_TIMEOUT_MS: u64 = 60_000;

/// MDB's preliminary DBC assessment from the shared release index and cached
/// DBC facts. Advisory only: the DBC makes the authoritative decision on boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DbcPreflight {
    pub result: &'static str,
    pub version: String,
    pub wake: bool,
}

/// Active MDB-side watch over a DBC check it woke in `stand-by`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DbcWatch {
    /// Dashboard was powered on for the check; waiting for DBC update activity
    /// until `deadline_ms`.
    WaitingForStart { deadline_ms: u64 },
    /// DBC entered `downloading` (before `start-dbc` owns dashboard power).
    /// Power off if the download terminates without entering install.
    WatchingDownload,
}

fn text_field(hash: &Hash, key: &str) -> String {
    match hash.get(key) {
        Some(Val::Text(t)) => t.clone(),
        Some(Val::Int(i)) => i.to_string(),
        Some(Val::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// True when a DBC OTA status means an update is actively in flight and
/// orchestration must not interfere. `pending-reboot` is excluded because the
/// staged image needs a power-on to activate; `error` and `staged-noop` are
/// terminal and may be retried.
pub(super) fn dbc_status_in_flight(status: &str) -> bool {
    matches!(status, "downloading" | "preparing" | "installing")
}

/// True when a DBC OTA status left behind on dashboard power-off is guaranteed
/// stale and safe for the MDB to reset to `idle`. `installing` and
/// `pending-reboot` are excluded because only the DBC can reconcile them.
fn dbc_status_stale_on_poweroff(status: &str) -> bool {
    matches!(status, "downloading" | "preparing")
}

/// True when a DBC OTA status is stable enough to cache across MDB reboots.
fn dbc_status_cacheable(status: &str) -> bool {
    matches!(status, "idle" | "pending-reboot" | "error" | "staged-noop")
}

impl Service {
    /// Whether the MDB is currently tracking a woken DBC check.
    pub fn is_dbc_orchestrating(&self) -> bool {
        self.dbc_watch.is_some()
    }

    /// Preflight the DBC from `index`, publish `preflight-*:dbc`, and wake or
    /// trigger the DBC when an update is waiting (or DBC version is unknown).
    pub(super) fn orchestrate_dbc(&mut self, bus: &mut dyn Bus, index: &ReleaseIndex) {
        if self.cfg.component != Component::Mdb || !self.cfg.orchestrate_dbc {
            return;
        }
        if self.dbc_watch.is_some() {
            log::info!("OTA mdb: DBC orchestration already in progress, skipping");
            return;
        }

        let preflight = self.preflight_dbc(bus, index);
        self.last_preflight_stamp = self.now.max(self.last_preflight_stamp.saturating_add(1));
        let stamp = self.last_preflight_stamp.to_string();
        let dbc_reporter = Reporter::new(Component::Dbc);
        if let Err(e) =
            dbc_reporter.set_dbc_preflight(bus, preflight.result, &preflight.version, &stamp)
        {
            log::warn!("OTA mdb: failed to publish DBC preflight: {e}");
        }
        if !preflight.wake {
            return;
        }

        // Refresh vehicle and DBC OTA facts right before deciding to wake.
        self.refresh_vehicle(bus);
        let dbc_status = self.read_dbc_ota_status(bus);
        if dbc_status_in_flight(&dbc_status) || self.dbc_updating {
            log::info!(
                "OTA mdb: DBC already active (status={dbc_status:?}, dbc_updating={}); skipping wake",
                self.dbc_updating
            );
            return;
        }

        if self.vehicle_state == "stand-by" {
            log::info!(
                "OTA mdb: DBC preflight={} version={:?}; powering on dashboard and queuing check-now",
                preflight.result,
                preflight.version
            );
            self.hold(bus, "dbc-orchestrate");
            if let Err(e) = bus.queue_send(Q_HARDWARE, CMD_DASHBOARD_ON.as_bytes()) {
                log::warn!("OTA mdb: failed to send dashboard:on: {e}");
                self.release_hold(bus, "dbc-orchestrate");
                return;
            }
            if let Err(e) = bus.queue_send(&update_queue(Component::Dbc), b"check-now") {
                log::warn!("OTA mdb: failed to queue DBC check-now: {e}");
                self.release_hold(bus, "dbc-orchestrate");
                let _ = bus.queue_send(Q_HARDWARE, CMD_DASHBOARD_OFF.as_bytes());
                return;
            }
            self.dbc_watch = Some(DbcWatch::WaitingForStart {
                deadline_ms: self.now.saturating_add(DBC_ACTIVITY_TIMEOUT_MS),
            });
            return;
        }

        // When parked with the dashboard already powered on, forward check-now
        // directly without taking ownership of dashboard power.
        if self.vehicle_state == "parked" && self.dashboard_power == Some(true) {
            log::info!(
                "OTA mdb: DBC preflight={} version={:?} while parked; queuing check-now",
                preflight.result,
                preflight.version
            );
            if let Err(e) = bus.queue_send(&update_queue(Component::Dbc), b"check-now") {
                log::warn!("OTA mdb: failed to queue DBC check-now: {e}");
            }
            return;
        }

        log::info!(
            "OTA mdb: vehicle state is {:?} (dashboard_power={:?}); deferring DBC wake",
            self.vehicle_state,
            self.dashboard_power
        );
    }

    /// Run DBC orchestration alone when MDB itself is in `PendingReboot` and a
    /// manual `check-now` arrives (e.g. retrying a failed DBC check while MDB
    /// is waiting to reboot). Never modifies `status:mdb` or MDB's phase.
    pub(super) fn check_dbc_only(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        if self.cfg.component != Component::Mdb
            || !self.cfg.orchestrate_dbc
            || self.dbc_watch.is_some()
        {
            return;
        }
        if !dev.clock_synced() {
            return;
        }
        dev.set_releases_url(&crate::config::effective_releases_url(
            &self.live, &self.cfg,
        ));
        match dev.release_index() {
            Ok(index) => self.orchestrate_dbc(bus, &index),
            Err(e) => {
                log::warn!(
                    "OTA mdb: DBC-only index fetch while {:?} failed: {e}",
                    self.phase
                );
            }
        }
    }

    /// Assess DBC update availability from `index` and bus/cached DBC facts.
    pub(super) fn preflight_dbc(&self, bus: &mut dyn Bus, index: &ReleaseIndex) -> DbcPreflight {
        let (dbc_version, dbc_variant) = match bus.state_get(StateKey::VersionDbc) {
            Ok(h) => (
                text_field(&h, "version_id").trim().to_string(),
                text_field(&h, "variant_id").trim().to_string(),
            ),
            Err(_) => (String::new(), String::new()),
        };

        let Some(dbc_channel) = self.resolve_dbc_channel(&dbc_version) else {
            return DbcPreflight {
                result: DBC_PREFLIGHT_UNKNOWN,
                version: String::new(),
                wake: false,
            };
        };

        let Some(release) = index.dbc_latest_for(dbc_channel.wire()) else {
            return DbcPreflight {
                result: DBC_PREFLIGHT_NO_RELEASE,
                version: String::new(),
                wake: false,
            };
        };

        if !dbc_variant.is_empty()
            && !release.variant.is_empty()
            && !crate::http::variant_matches(&release.variant, &dbc_variant)
        {
            return DbcPreflight {
                result: DBC_PREFLIGHT_NO_RELEASE,
                version: String::new(),
                wake: false,
            };
        }

        if validate_release_tag(&release.tag, dbc_channel).is_err() {
            return DbcPreflight {
                result: DBC_PREFLIGHT_UNKNOWN,
                version: String::new(),
                wake: false,
            };
        }

        if dbc_version.is_empty() {
            log::info!(
                "OTA mdb: DBC version unknown; release {} exists on {}",
                release.tag,
                dbc_channel.wire()
            );
            return DbcPreflight {
                result: DBC_PREFLIGHT_UNKNOWN,
                version: release.tag.clone(),
                wake: true,
            };
        }

        if !is_version_newer(&release.tag, &dbc_version, dbc_channel) {
            return DbcPreflight {
                result: DBC_PREFLIGHT_UP_TO_DATE,
                version: release.tag.clone(),
                wake: false,
            };
        }

        DbcPreflight {
            result: DBC_PREFLIGHT_AVAILABLE,
            version: release.tag.clone(),
            wake: true,
        }
    }

    /// Effective DBC channel: `updates.dbc.channel` > inferred from DBC version
    /// > MDB's own resolved channel.
    fn resolve_dbc_channel(&self, dbc_version: &str) -> Option<Channel> {
        self.live
            .dbc_channel
            .or_else(|| infer_channel_from_version(dbc_version))
            .or_else(|| self.resolved_channel())
    }

    /// Drive the active `DbcWatch` on every `advance_work()` tick.
    pub(super) fn advance_dbc_watch(&mut self, bus: &mut dyn Bus) {
        if self.cfg.component != Component::Mdb {
            return;
        }
        let Some(watch) = self.dbc_watch.clone() else {
            return;
        };

        // Vehicle left stand-by (e.g. rider unlocked, or shutting-down after
        // complete-dbc): relinquish dashboard power control.
        if self.vehicle_state != "stand-by" {
            log::info!(
                "OTA mdb: vehicle state is {:?} during DBC watch; releasing watch",
                self.vehicle_state
            );
            self.dbc_watch = None;
            self.release_hold(bus, "dbc-orchestrate");
            return;
        }

        let dbc_status = self.read_dbc_ota_status(bus);
        match watch {
            DbcWatch::WaitingForStart { deadline_ms } => {
                if self.dbc_updating || matches!(dbc_status.as_str(), "preparing" | "installing") {
                    log::info!(
                        "OTA mdb: DBC install started (status={dbc_status:?}, dbc_updating={}); handing off",
                        self.dbc_updating
                    );
                    self.dbc_watch = None;
                    self.release_hold(bus, "dbc-orchestrate");
                    return;
                }
                if dbc_status == "downloading" {
                    log::info!(
                        "OTA mdb: DBC download started; releasing wake hold and watching download"
                    );
                    self.dbc_watch = Some(DbcWatch::WatchingDownload);
                    self.release_hold(bus, "dbc-orchestrate");
                    return;
                }
                if self.now >= deadline_ms {
                    self.dbc_watch = None;
                    self.release_hold(bus, "dbc-orchestrate");
                    if self.vehicle_state == "stand-by" && !self.dbc_updating {
                        log::info!(
                            "OTA mdb: DBC did not start updating within {}s; sending dashboard:off",
                            DBC_ACTIVITY_TIMEOUT_MS / 1000
                        );
                        if let Err(e) = bus.queue_send(Q_HARDWARE, CMD_DASHBOARD_OFF.as_bytes()) {
                            log::warn!("OTA mdb: failed to send dashboard:off: {e}");
                        }
                    }
                }
            }
            DbcWatch::WatchingDownload => {
                if self.dbc_updating || matches!(dbc_status.as_str(), "preparing" | "installing") {
                    log::info!("OTA mdb: DBC entered install phase; handing off");
                    self.dbc_watch = None;
                    return;
                }
                if self.dashboard_power == Some(false) {
                    self.dbc_watch = None;
                    return;
                }
                if matches!(dbc_status.as_str(), "error" | "idle" | "staged-noop") {
                    self.dbc_watch = None;
                    if self.vehicle_state == "stand-by" && !self.dbc_updating {
                        log::info!(
                            "OTA mdb: DBC download ended with status={dbc_status:?} without install; sending dashboard:off"
                        );
                        if let Err(e) = bus.queue_send(Q_HARDWARE, CMD_DASHBOARD_OFF.as_bytes()) {
                            log::warn!("OTA mdb: failed to send dashboard:off: {e}");
                        }
                    }
                }
            }
        }
    }

    /// MDB-only: when `vehicle.dashboard:power` transitions to `off`, clear
    /// frozen `downloading`/`preparing` DBC status that would otherwise block
    /// future orchestration and MDB reboots.
    pub(super) fn on_dashboard_power_off(&mut self, bus: &mut dyn Bus) {
        if self.cfg.component != Component::Mdb {
            return;
        }
        let dbc_status = self.read_dbc_ota_status(bus);
        if !dbc_status_stale_on_poweroff(&dbc_status) {
            return;
        }
        log::info!("OTA mdb: DBC powered off while status={dbc_status}; clearing stale state");
        let dbc_reporter = Reporter::new(Component::Dbc);
        if let Err(e) = dbc_reporter.set_idle(bus) {
            log::warn!("OTA mdb: failed to clear stale DBC status: {e}");
        }
    }

    /// MDB-only: restore cached DBC facts into the bus when `version:dbc` is
    /// absent, or persist changed live DBC facts to disk.
    pub(super) fn sync_dbc_state_cache(&mut self, bus: &mut dyn Bus) {
        if self.cfg.component != Component::Mdb {
            return;
        }
        let ver = bus.state_get(StateKey::VersionDbc).ok().unwrap_or_default();
        let running = text_field(&ver, "version_id").trim().to_string();
        let variant = text_field(&ver, "variant_id").trim().to_string();
        let ota = bus.state_get(StateKey::Ota).ok().unwrap_or_default();
        let status = text_field(&ota, &field(F_STATUS, Component::Dbc));
        let target = text_field(&ota, &field(F_UPDATE_VERSION, Component::Dbc));
        let origin = text_field(&ota, &field(F_STATE_ORIGIN, Component::Dbc));

        if running.is_empty() {
            self.restore_dbc_state_cache(bus);
            return;
        }
        if origin == STATE_ORIGIN_CACHED || !dbc_status_cacheable(&status) {
            return;
        }

        let snapshot = DbcSnapshot {
            running_version: running,
            variant_id: variant,
            target_version: target,
            status,
        };
        if self.last_persisted_dbc.as_ref() == Some(&snapshot) {
            return;
        }
        // Check disk once so restarts with identical live facts avoid a flash write.
        if self.last_persisted_dbc.is_none() {
            if let Ok(Some(existing)) = dbcstate::load_snapshot(&self.dbc_state_cache_path) {
                if existing == snapshot {
                    self.last_persisted_dbc = Some(snapshot);
                    return;
                }
            }
        }
        match dbcstate::save_snapshot(&self.dbc_state_cache_path, &snapshot) {
            Ok(()) => {
                self.last_persisted_dbc = Some(snapshot);
            }
            Err(e) => {
                log::warn!(
                    "OTA mdb: cannot persist DBC state cache {}: {e}",
                    self.dbc_state_cache_path.display()
                );
            }
        }
    }

    fn restore_dbc_state_cache(&mut self, bus: &mut dyn Bus) {
        if self.dbc_cache_restore_checked {
            return;
        }
        self.dbc_cache_restore_checked = true;
        let snapshot = match dbcstate::load_snapshot(&self.dbc_state_cache_path) {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => {
                log::warn!(
                    "OTA mdb: cannot read DBC state cache {}: {e}",
                    self.dbc_state_cache_path.display()
                );
                return;
            }
        };
        let mut ver_fields = vec![(
            "version_id".to_string(),
            Val::Text(snapshot.running_version.clone()),
        )];
        if !snapshot.variant_id.is_empty() {
            ver_fields.push((
                "variant_id".to_string(),
                Val::Text(snapshot.variant_id.clone()),
            ));
        }
        if bus.state_push(StateKey::VersionDbc, &ver_fields).is_err() {
            return;
        }
        let mut ota_fields = vec![(
            field(F_STATE_ORIGIN, Component::Dbc),
            Val::Text(STATE_ORIGIN_CACHED.to_string()),
        )];
        if !snapshot.status.is_empty() {
            ota_fields.push((
                field(F_STATUS, Component::Dbc),
                Val::Text(snapshot.status.clone()),
            ));
        }
        if !snapshot.target_version.is_empty() {
            ota_fields.push((
                field(F_UPDATE_VERSION, Component::Dbc),
                Val::Text(snapshot.target_version.clone()),
            ));
        }
        let _ = bus.state_push(StateKey::Ota, &ota_fields);
        self.last_persisted_dbc = Some(snapshot.clone());
        log::info!(
            "OTA mdb: restored cached DBC state (running={} status={})",
            snapshot.running_version,
            snapshot.status
        );
    }

    pub(super) fn read_dbc_ota_status(&self, bus: &mut dyn Bus) -> String {
        bus.state_get(StateKey::Ota)
            .ok()
            .map(|h| text_field(&h, &field(F_STATUS, Component::Dbc)))
            .unwrap_or_default()
    }

    /// Reason MDB activation reboot must be deferred for DBC safety, or `None`
    /// when safe to reboot.
    pub(super) fn mdb_reboot_defer_reason(&self, bus: &mut dyn Bus) -> Option<&'static str> {
        if self.dbc_watch.is_some() {
            return Some("DBC orchestrated check is still watching for startup");
        }
        if self.dbc_updating {
            return Some("DBC update lifecycle has not finished");
        }
        if dbc_status_in_flight(&self.read_dbc_ota_status(bus)) {
            return Some("DBC update is still in flight");
        }
        if self.dashboard_power == Some(true) {
            return Some("dashboard shutdown has not finished");
        }
        None
    }
}
