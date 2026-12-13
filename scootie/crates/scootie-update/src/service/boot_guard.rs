//! Boot-region update guard: fail-closed preconditions, power/DBC
//! acknowledgement, and verified bootloader writes.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use super::{Phase, Service, BOOT_GUARD_TIMEOUT_MS};
use crate::bus::{inhibit_member, Bus, Q_UPDATE, SET_POWER_INHIBITS};
use crate::config::Component;
use crate::device::UpdateTransport;

impl Service {
    /// The boot-region update. Fails **closed**: every guard runs before the
    /// write, and no guard failure can reach the write.
    ///
    /// The order is the contract:
    /// 1. the commit gate is not evaluating a rootfs (a bootloader write in the
    ///    same window would be unattributable);
    /// 2. the rootfs is settled — the durable observation *and* the projection
    ///    say `NoUpdate`, so a stale projection is refused, not trusted;
    /// 3. the durable attempt record refuses a same-boot retry and a write a
    ///    gate rollback discarded;
    /// 4. the packaged asset identity (manifest + IVT-v2) and the region
    ///    comparison;
    /// 5. acquire the persistent block and begin asynchronous acknowledgement;
    /// 6. DBC lifecycle acknowledgement and fresh safety checks before writing.
    pub fn maybe_boot_update(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
    ) -> Result<(), String> {
        // 1. Never beside the gate.
        if self.gate_window_open() {
            return Ok(());
        }

        // 2. Read one fresh snapshot. A pending rootfs cannot supply boot
        // assets, even when its running/pending identities are ambiguous.
        let state = match dev.update_state() {
            Ok(state) => state,
            Err(e) => {
                let msg = format!("check rootfs state: {e}");
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
        };
        if !state.settled() {
            let msg = format!(
                "rootfs update is not settled: phase={:?} needs_reboot={} needs_commit={}",
                state.observation.phase,
                state.needs_reboot(),
                state.needs_commit()
            );
            self.fail(bus, "install-failed", &msg);
            return Err(msg);
        }

        // 3. The attempt record: a write attempted in this boot is never
        //    retried in this boot (a partial region write is not safely
        //    repeatable), and an attempt a gate rollback named is discarded,
        //    never re-armed.
        let boot_id = match dev.read_boot_id() {
            Ok(boot_id) if !boot_id.trim().is_empty() => boot_id,
            Ok(_) => {
                let msg = "boot ID is empty; refusing the boot write".to_string();
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
            Err(e) => {
                let msg = format!("read boot ID: {e}");
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
        };
        let stored = match self.boot_store.load() {
            Ok(attempt) => attempt,
            Err(e) => {
                let msg = format!("read boot attempt marker: {e}");
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
        };
        if let Some(attempt) = stored {
            if self.boot_attempt_discarded(&attempt) {
                if !attempt.discarded {
                    let mut discarded = attempt;
                    discarded.discarded = true;
                    let _ = self.boot_store.save(&discarded);
                }
                return Ok(());
            }
            if (attempt.armed || attempt.written) && attempt.boot_id == boot_id {
                return Ok(());
            }
            // A new boot: a discarded record belonged to the previous attempt.
            if attempt.discarded {
                let _ = self.boot_store.clear();
            }
        }

        // 4a. Asset identity: reads and validates `manifest.sha256` and the
        //     IVT-v2 structure. A corrupt bundle is a refusal; an image that
        //     carries no bundle at all cannot honour a requested boot update,
        //     which is published loudly instead of silently skipped.
        let asset = match dev.boot_asset_identity() {
            Ok(Some(identity)) if !identity.trim().is_empty() => identity,
            Ok(_) => {
                let msg = "boot region update not available: this image carries no \
                           U-Boot boot asset bundle"
                    .to_string();
                self.fail(bus, "boot-not-available", &msg);
                return Err(msg);
            }
            Err(e) => {
                let msg = format!("verify boot assets: {e}");
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
        };
        // 4b. Already current? An error here is a refusal, never "up to date".
        match dev.boot_up_to_date() {
            Ok(true) => {
                log::info!(
                    "OTA {} bootloader already current",
                    self.cfg.component.wire()
                );
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => {
                let msg = format!("compare boot region: {e}");
                self.fail(bus, "install-failed", &msg);
                return Err(msg);
            }
        }
        if self.cfg.component == Component::Dbc && self.dbc_updating {
            return Err("DBC lifecycle already active".to_string());
        }

        // 5. Acquire the persistent power block.
        let member = inhibit_member(self.cfg.component, "boot");
        if bus.set_add(SET_POWER_INHIBITS, &member).is_err() {
            let msg = "acquire boot power block failed".to_string();
            self.fail(bus, "install-failed", &msg);
            return Err(msg);
        }
        self.held.insert("boot".to_string(), member.clone());

        // Record the attempt before the block is acknowledged. A crash between
        // here and the write leaves an armed attempt that this boot refuses to
        // retry: fail closed until the boot ID changes.
        let attempt = crate::boot::Attempt {
            boot_id,
            asset: asset.clone(),
            artifact: state.observation.committed_artifact.clone(),
            armed: true,
            written: false,
            discarded: false,
        };
        if let Err(e) = self.boot_store.save(&attempt) {
            self.release_hold(bus, "boot");
            let msg = format!("record boot attempt: {e}");
            self.fail(bus, "install-failed", &msg);
            return Err(msg);
        }

        // The supervisor starts us independently of pm. Give its next ticks
        // time to process the hold instead of failing a one-shot startup race.
        log::info!(
            "OTA {} bootloader changed; waiting for power protection",
            self.cfg.component.wire()
        );
        self.boot_asset = Some(asset);
        self.boot_guard_deadline = self.now.saturating_add(BOOT_GUARD_TIMEOUT_MS);
        self.boot_dbc_started = false;
        self.busy = true;
        self.phase = Phase::BootInstalling;
        Ok(())
    }

    /// Whether the durable commit gate discarded the rootfs attempt this boot
    /// write belongs to. Same boot ID is the same attempt; the artifact test
    /// covers a record written before an artifact identity was available, and
    /// the quarantine covers a rollback whose marker has already been cleared.
    fn boot_attempt_discarded(&self, attempt: &crate::boot::Attempt) -> bool {
        if let Ok(Some(marker)) = self.gate_store.load() {
            if marker.rollback_attempted
                && (marker.boot_id == attempt.boot_id
                    || (!attempt.artifact.is_empty() && marker.artifact == attempt.artifact))
            {
                return true;
            }
        }
        if !attempt.artifact.is_empty() {
            if let Ok(true) = self.gate_store.quarantined(&attempt.artifact) {
                return true;
            }
        }
        false
    }

    /// Power-manager must have **processed** the block, proven by republishing
    /// it in `power-manager:busy-services` as a `block` field under the same
    /// member name held in `power:inhibits`.
    fn power_observed(&mut self, bus: &mut dyn Bus) -> bool {
        let awake = matches!(
            bus.state_get(StateKey::PowerManager).ok().and_then(|h| match h.get("state") {
                Some(Val::Text(t)) => Some(t.clone()),
                _ => None,
            }),
            Some(s) if matches!(
                s.as_str(),
                "running" | "suspending-pending" | "suspending-imminent"
            )
        );
        if !awake {
            return false;
        }
        let Some(member) = self.held.get("boot").cloned() else {
            return false;
        };
        if !matches!(bus.set_has(SET_POWER_INHIBITS, &member), Ok(true)) {
            return false;
        }
        let ack = bus
            .state_get(StateKey::PowerManagerBusy)
            .ok()
            .and_then(|h| h.get(&member).cloned());
        matches!(&ack, Some(Val::Text(t)) if t == "block")
    }

    /// End only the DBC lifecycle this boot operation requested. FIFO cleanup
    /// follows even an ambiguous start reply; another updater's lifecycle is
    /// never cleared.
    pub(super) fn complete_boot_dbc(&mut self, bus: &mut dyn Bus) {
        if self.boot_dbc_started && bus.queue_send(Q_UPDATE, b"complete-dbc").is_ok() {
            self.boot_dbc_started = false;
        }
    }

    fn abort_boot_before_write(&mut self, bus: &mut dyn Bus, message: &str) {
        log::warn!(
            "OTA {} bootloader update aborted: {message}",
            self.cfg.component.wire()
        );
        self.complete_boot_dbc(bus);
        self.release_hold(bus, "boot");
        self.boot_asset = None;
        // No region write was attempted, so a service restart can safely retry.
        let _ = self.boot_store.clear();
        self.fail(bus, "install-failed", message);
    }

    pub(super) fn boot_write_step(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        // The gate can open between arming and this advance. Defer without
        // writing beside a rootfs being evaluated.
        if self.gate_window_open() {
            self.complete_boot_dbc(bus);
            self.release_hold(bus, "boot");
            let _ = self.boot_store.clear();
            self.boot_asset = None;
            self.phase = Phase::Idle;
            self.busy = false;
            self.boot_pending = true;
            return;
        }
        // Read a fresh snapshot; cached state after a broker failure is not
        // evidence that the scooter is stationary or that its rail is held.
        let vehicle = match bus.state_get_fresh(StateKey::Vehicle) {
            Ok(vehicle) => vehicle,
            Err(_) => {
                self.abort_boot_before_write(bus, "read vehicle boot safety state failed");
                return;
            }
        };
        let safe =
            matches!(vehicle.get("state"), Some(Val::Text(s)) if s == "parked" || s == "stand-by");
        if self.dbc_poweroff_seen || !safe {
            self.abort_boot_before_write(bus, "vehicle is not safe for a boot write");
            return;
        }
        let dbc_active = matches!(vehicle.get("dbc-updating"), Some(Val::Bool(true)))
            || matches!(vehicle.get("dbc-updating"), Some(Val::Text(s)) if s == "true");
        if self.now >= self.boot_guard_deadline {
            // Name what actually timed out: the MDB never waits for the DBC,
            // which is a different computer on the other end of the vehicle.
            let what = match self.cfg.component {
                Component::Mdb => "power-manager did not report the boot block as processed",
                Component::Dbc => {
                    "power-manager/scootie-vehicle did not acknowledge the boot lifecycle"
                }
            };
            self.abort_boot_before_write(
                bus,
                &format!("{what} within {}s", BOOT_GUARD_TIMEOUT_MS / 1000),
            );
            return;
        }
        if !self.power_observed(bus) {
            if self.boot_dbc_started {
                self.abort_boot_before_write(bus, "processed boot power block not observed");
            }
            return;
        }
        if self.cfg.component == Component::Dbc {
            if !self.boot_dbc_started {
                if dbc_active {
                    self.abort_boot_before_write(bus, "DBC lifecycle already active");
                    return;
                }
                self.boot_dbc_started = true;
                if bus.queue_send(Q_UPDATE, b"start-dbc").is_err() {
                    self.abort_boot_before_write(bus, "start DBC boot lifecycle failed");
                }
                // Wait for scootie-vehicle to process the request, not merely
                // for the broker to accept the queue entry.
                return;
            }
            if !dbc_active {
                return;
            }
            if self.reporter.set_heartbeat(bus, self.now).is_err() {
                self.abort_boot_before_write(bus, "publish DBC boot heartbeat failed");
                return;
            }
        }
        let settled = matches!(dev.update_state(), Ok(s) if s.settled());
        if !settled {
            self.abort_boot_before_write(bus, "rootfs update is not settled before boot write");
            return;
        }
        if self.reporter.set_installing(bus).is_err() || !self.power_observed(bus) {
            self.abort_boot_before_write(
                bus,
                "boot install status or processed power block unavailable",
            );
            return;
        }
        log::info!(
            "OTA {} writing verified bootloader",
            self.cfg.component.wire()
        );
        match dev.boot_write() {
            Ok(()) => {
                log::info!(
                    "OTA {} bootloader updated and verified",
                    self.cfg.component.wire()
                );
                self.complete_boot_dbc(bus);
                self.release_hold(bus, "boot");
                if let Ok(Some(mut attempt)) = self.boot_store.load() {
                    attempt.written = true;
                    attempt.armed = false;
                    attempt.asset = self.boot_asset.clone().unwrap_or(attempt.asset);
                    let _ = self.boot_store.save(&attempt);
                }
                self.boot_asset = None;
                let target = self.target.clone();
                let _ = self.reporter.set_pending_reboot(bus, target.as_deref());
                self.phase = Phase::PendingReboot;
                self.reboot_manual = Some(false);
                self.reboot_pushed = false;
            }
            Err(e) => {
                log::warn!(
                    "OTA {} bootloader write failed: {e}",
                    self.cfg.component.wire()
                );
                // Release the block and publish the honest failure. The armed
                // attempt stays on disk so the boot ID guard refuses a retry in
                // this boot; the next boot may try again.
                self.complete_boot_dbc(bus);
                self.release_hold(bus, "boot");
                self.boot_asset = None;
                self.fail(bus, e.install_code(), &format!("boot write: {e}"));
            }
        }
    }
}
