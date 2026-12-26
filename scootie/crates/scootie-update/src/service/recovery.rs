//! Startup recovery, pre-reboot reconciliation, and crash-recoverable commit
//! verification.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use super::{Phase, Service};
use crate::bus::{field, Bus, CMD_REBOOT, F_COMPLETION_PENDING, Q_POWER, Q_UPDATE};
use crate::config::Component;
use crate::device::{UpdateObservation, UpdatePhase, UpdateState, UpdateTransport};

impl Service {
    /// Startup recovery: reconstruct the pending install lifecycle from the
    /// durable record and decide, from the **running** version, whether a commit
    /// is owed.
    ///
    /// The bus is an output of this reconciliation, never its source: the
    /// durable store is authoritative for pending identity.
    pub(crate) fn recover_pending(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        let _ = self.recover_state(bus, dev);
    }

    pub(crate) fn recover_state(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
    ) -> Result<(), String> {
        let state = match dev.update_state() {
            Ok(state) => state,
            Err(e) => {
                return Err(self.recovery_failed(bus, &format!("observe install state: {e}")));
            }
        };

        match state.observation.phase {
            UpdatePhase::NoUpdate => {
                // A verified commit can finish incompletely: idle may already
                // be published while the completion record still waits for
                // `complete-dbc`. Retry it before anything else republishes
                // state, and fail closed when the record names another
                // artifact (never clear it, never re-install).
                self.retry_pending_completion(bus, &state.observation.committed_artifact)?;
                // A committed-but-unrecorded rootfs: the slot that booted is
                // newer than the published `version_id` (the publishing link
                // has not caught up). Adopt and republish it; never re-install
                // the release already running.
                self.reconcile_settled_rootfs(
                    bus,
                    &state.observation.committed_version,
                    &state.running_version,
                );
                self.prune_quarantine_for(&state.running_version);
                Ok(())
            }

            UpdatePhase::Inconsistent => Err(self.recovery_failed(
                bus,
                "an install was started and never reported; refusing to proceed",
            )),

            UpdatePhase::NeedsCommit => {
                if state.needs_commit() {
                    self.commit_verified(bus, dev, &state)
                } else if state.needs_reboot() {
                    if self.cfg.component == Component::Dbc {
                        // The DBC pre-reboot case is resolved by the activation
                        // attempt (stale marker, same-boot retry, refusal) —
                        // never by a blind second reboot.
                        return self.dbc_pre_reboot(bus, dev, &state);
                    }
                    self.mdb_pre_reboot(bus, dev, &state)
                } else {
                    // Commit-enter but the running rootfs matches neither side:
                    // never commit, never silently roll back.
                    Err(self.recovery_failed(
                        bus,
                        &format!(
                            "refusing to commit: running version {:?} matches neither pending {:?} nor committed {:?}",
                            state.running_version, state.observation.pending_version, state.observation.committed_version
                        ),
                    ))
                }
            }
        }
    }

    /// Startup completion retry: the DBC's verified commit finished at or after
    /// the idle publish but before `complete-dbc` was accepted, leaving
    /// `completion-pending:dbc` set. The record must name the artifact actually
    /// committed; then finish runs again — idle is idempotent, `complete-dbc`
    /// goes out once, and the record is cleared last. A record naming anything
    /// else fails closed with no mutation: never clear it, never re-install,
    /// never roll back.
    fn retry_pending_completion(
        &mut self,
        bus: &mut dyn Bus,
        committed_artifact: &str,
    ) -> Result<(), String> {
        if self.cfg.component != Component::Dbc {
            return Ok(());
        }
        let completion = field(F_COMPLETION_PENDING, Component::Dbc);
        let record = bus
            .state_get(StateKey::Ota)
            .ok()
            .and_then(|h| match h.get(&completion) {
                Some(Val::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if record.is_empty() {
            return Ok(());
        }
        if record != committed_artifact {
            return Err(self.recovery_failed(
                bus,
                &format!(
                    "pending DBC lifecycle completion {record:?} does not match committed artifact {committed_artifact:?}"
                ),
            ));
        }
        self.finish_verified_update(bus, committed_artifact)
            .map_err(|e| self.recovery_failed(bus, &e))
    }

    /// Publish the committed/running version as the component's installed
    /// version and track it locally. The caller decides when a publish is owed;
    /// this one place owns the bus key and the local mirror.
    fn publish_installed_version(&mut self, bus: &mut dyn Bus, version: &str) {
        let key = match self.cfg.component {
            Component::Mdb => StateKey::VersionMdb,
            Component::Dbc => StateKey::VersionDbc,
        };
        let _ = bus.state_push(
            key,
            &[("version_id".to_string(), Val::Text(version.to_string()))],
        );
        self.installed = version.to_string();
    }

    /// Reconcile a settled rootfs whose committed version differs from the
    /// published `version_id`: adopt the committed version and republish it,
    /// then idle. This is the post-update boot where the publishing link has
    /// not caught up; it prevents the next check from re-installing the
    /// release that is already running. Never overwrites the bus when the
    /// running rootfs itself disagrees with `committed_version`.
    fn reconcile_settled_rootfs(
        &mut self,
        bus: &mut dyn Bus,
        committed_version: &str,
        running_version: &str,
    ) {
        let committed = committed_version.trim();
        if committed.is_empty() {
            return;
        }
        let running = running_version.trim();
        if !running.is_empty() && !crate::device::same_version(running, committed) {
            return;
        }
        let key = match self.cfg.component {
            Component::Mdb => StateKey::VersionMdb,
            Component::Dbc => StateKey::VersionDbc,
        };
        let published = bus
            .state_get(key)
            .ok()
            .and_then(|h| match h.get("version_id") {
                Some(Val::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if crate::device::same_version(&published, committed) {
            return;
        }
        self.publish_installed_version(bus, committed);
        let _ = self.reporter.set_idle(bus);
    }

    /// The MDB branch of the pending-commit recovery for the pre-reboot case:
    /// distinguish a same-boot service restart (still waiting for the standby
    /// reboot) from a post-reboot return onto the committed slot (U-Boot
    /// auto-rollback before `scootie-update` started, or an unswitched slot) so
    /// the MDB never enters an infinite 3-minute reboot cycle.
    fn mdb_pre_reboot(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        let boot_id = dev
            .read_boot_id()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Ok(Some(attempted)) = crate::dbcstate::load(&self.activation_attempt_path) {
            if attempted.artifact == state.observation.pending_artifact {
                if let Some(current) = boot_id.as_deref() {
                    if attempted.boot_id != current {
                        return self.finalize_rolled_back_mdb_activation(bus, dev, state);
                    }
                }
            }
        }

        if dev.boot_upgrade_armed() == Some(false) {
            // U-Boot is already disarmed / pointing back at the booted
            // committed slot (e.g. `mender_altbootcmd` reverted an unbootable
            // slot before an activation attempt marker existed). Rebooting
            // would only loop forever.
            return self.finalize_rolled_back_mdb_activation(bus, dev, state);
        }

        if let Some(current) = boot_id {
            if !state.observation.pending_artifact.is_empty() {
                let attempt = crate::dbcstate::ActivationAttempt::new(
                    state.observation.pending_artifact.clone(),
                    current,
                );
                let _ = crate::dbcstate::save(&self.activation_attempt_path, &attempt);
            }
        }
        let _ = self
            .reporter
            .set_pending_reboot(bus, Some(&state.observation.pending_version));
        self.phase = Phase::PendingReboot;
        self.reboot_manual = Some(false);
        self.reboot_pushed = false;
        Ok(())
    }

    /// Finalize an MDB activation that already rebooted (or whose bootloader
    /// already disarmed) and returned on the committed slot: quarantine the
    /// rejected artifact, settle U-Boot + `install-state`, drop stale source
    /// indexes, publish idle/rolled-back, and never reboot again.
    fn finalize_rolled_back_mdb_activation(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        log::warn!(
            "OTA mdb activation of {} returned on committed slot {}; finalizing rollback instead of rebooting again",
            state.observation.pending_artifact,
            state.running_version
        );
        if !state.observation.pending_artifact.is_empty() {
            self.gate_store
                .add_quarantine(&state.observation.pending_artifact)
                .map_err(|e| {
                    self.recovery_failed(
                        bus,
                        &format!(
                            "quarantine rolled-back MDB artifact {}: {e}",
                            state.observation.pending_artifact
                        ),
                    )
                })?;
        }
        dev.finalize_rollback().map_err(|e| {
            self.recovery_failed(bus, &format!("finalize rolled-back MDB activation: {e}"))
        })?;
        let index = self.cfg.index_path();
        crate::sourceindex::clear_at(&index);
        crate::sourceindex::clear_pending_at(&index);
        self.index_running_slot();
        crate::dbcstate::clear(&self.activation_attempt_path).map_err(|e| {
            self.recovery_failed(
                bus,
                &format!("clear MDB activation attempt after rollback: {e}"),
            )
        })?;
        self.publish_installed_version(bus, &state.running_version);
        self.reporter.set_idle(bus).map_err(|e| {
            self.recovery_failed(bus, &format!("publish rolled-back MDB activation: {e}"))
        })?;
        self.publish_gate(
            bus,
            crate::commitgate::VERDICT_ROLLED_BACK,
            "the bootloader reverted to the committed slot",
        );
        self.phase = Phase::Idle;
        self.reboot_pushed = false;
        Ok(())
    }

    /// The DBC branch of the pending-commit recovery for the pre-reboot case:
    /// the record says a trial boot is owed but the committed rootfs is
    /// running, and the activation record tells whether the reboot already
    /// happened.
    fn dbc_pre_reboot(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        let boot_id = match dev.read_boot_id() {
            Ok(boot_id) if !boot_id.trim().is_empty() => boot_id,
            Ok(_) => {
                let msg = "boot ID is empty; refusing the DBC activation".to_string();
                self.fail(bus, "recovery-failed", &msg);
                return Err(msg);
            }
            Err(e) => return Err(self.recovery_failed(bus, &format!("read current boot ID: {e}"))),
        };
        let attempted = crate::dbcstate::load(&self.activation_attempt_path)
            .map_err(|e| self.recovery_failed(bus, &format!("read DBC activation attempt: {e}")))?;

        if let Some(attempted) = attempted
            .as_ref()
            .filter(|attempt| attempt.artifact == state.observation.pending_artifact)
        {
            if attempted.boot_id != boot_id {
                // The activation reboot already happened and came back on the
                // committed rootfs: the pending record is stale.
                // Settle the rollback instead of rebooting forever.
                return self.finalize_rolled_back_activation(bus, dev, state);
            }
            if self.dbc_activation_retried {
                // The reboot was already asked for in this boot; report the
                // pending reboot instead of clearing and retrying again.
                self.publish_activation_pending(bus, state);
                return Ok(());
            }
            // The same-boot marker is the evidence that the reboot request
            // never completed: clear it and retry exactly once.
            crate::dbcstate::clear(&self.activation_attempt_path).map_err(|e| {
                self.recovery_failed(bus, &format!("clear unperformed activation attempt: {e}"))
            })?;
            self.dbc_activation_retried = true;
            self.request_dbc_activation_reboot(bus, dev)?;
            self.publish_activation_pending(bus, state);
            return Ok(());
        }

        // No record for this artifact: the install-to-reboot gap. Save and ask
        // for the reboot once.
        self.request_dbc_activation_reboot(bus, dev)?;
        self.publish_activation_pending(bus, state);
        Ok(())
    }

    fn publish_activation_pending(&mut self, bus: &mut dyn Bus, state: &UpdateState) {
        let _ = self
            .reporter
            .set_pending_reboot(bus, Some(&state.observation.pending_version));
        self.phase = Phase::PendingReboot;
        self.reboot_manual = Some(false);
        self.reboot_pushed = true;
    }

    /// Finalize an activation that was attempted in an earlier boot when the
    /// committed rootfs came back. Quarantine the artifact, settle the rollback,
    /// clear the attempt record, publish idle — and do not reboot.
    fn finalize_rolled_back_activation(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        if !state.observation.pending_artifact.is_empty() {
            self.gate_store
                .add_quarantine(&state.observation.pending_artifact)
                .map_err(|e| {
                    self.recovery_failed(
                        bus,
                        &format!(
                            "quarantine rolled-back DBC artifact {}: {e}",
                            state.observation.pending_artifact
                        ),
                    )
                })?;
        }
        dev.finalize_rollback().map_err(|e| {
            self.recovery_failed(bus, &format!("finalize rolled-back DBC activation: {e}"))
        })?;
        let index = self.cfg.index_path();
        crate::sourceindex::clear_at(&index);
        crate::sourceindex::clear_pending_at(&index);
        self.index_running_slot();
        crate::dbcstate::clear(&self.activation_attempt_path).map_err(|e| {
            self.recovery_failed(
                bus,
                &format!("clear DBC activation attempt after rollback: {e}"),
            )
        })?;
        self.publish_installed_version(bus, &state.running_version);
        self.reporter.set_idle(bus).map_err(|e| {
            self.recovery_failed(bus, &format!("publish rolled-back DBC activation: {e}"))
        })?;
        self.phase = Phase::Idle;
        Ok(())
    }

    /// Save `{pending_artifact, current boot_id}` atomically **before** the
    /// reboot that activates a DBC rootfs, then request the reboot. A reboot
    /// that fails keeps the record: it is the only evidence the next boot has to
    /// tell "the reboot never happened" from "we came back on the committed
    /// rootfs". Also the hook the DBC activation calls before powering the DBC.
    pub(crate) fn request_dbc_activation_reboot(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
    ) -> Result<(), String> {
        let observation = dev.observe_install().map_err(|e| {
            self.recovery_failed(
                bus,
                &format!("observe pending DBC update before reboot: {e}"),
            )
        })?;
        if observation.pending_artifact.is_empty() {
            let msg = "refusing DBC rootfs reboot without a pending install artifact".to_string();
            self.fail(bus, "recovery-failed", &msg);
            return Err(msg);
        }
        let boot_id = match dev.read_boot_id() {
            Ok(boot_id) if !boot_id.trim().is_empty() => boot_id,
            Ok(_) => {
                let msg = "boot ID is empty; refusing the DBC activation".to_string();
                self.fail(bus, "recovery-failed", &msg);
                return Err(msg);
            }
            Err(e) => return Err(self.recovery_failed(bus, &format!("read DBC boot ID: {e}"))),
        };
        let attempt =
            crate::dbcstate::ActivationAttempt::new(observation.pending_artifact, boot_id);
        crate::dbcstate::save(&self.activation_attempt_path, &attempt).map_err(|e| {
            self.recovery_failed(bus, &format!("persist DBC activation attempt: {e}"))
        })?;
        // On real hardware, the DBC has no local `scootie-pm` and its bus
        // bridges to the MDB, so `TargetTransport::local_reboot` runs
        // `/sbin/reboot` locally instead of pushing `reboot` to MDB's
        // `scooter:power`. Scripted test transports return `None` and observe
        // the bus queue.
        if let Some(res) = dev.local_reboot() {
            if let Err(e) = res {
                let msg = format!("reboot DBC locally: {e}");
                self.fail(bus, "reboot-failed", &msg);
                return Err(msg);
            }
            return Ok(());
        }
        if let Err(e) = bus.queue_send(Q_POWER, CMD_REBOOT.as_bytes()) {
            let msg = format!("reboot DBC locally: {e}");
            self.fail(bus, "reboot-failed", &msg);
            return Err(msg);
        }
        Ok(())
    }

    /// Issue one `commit`, then re-observe and require all post-conditions
    /// before any success is reported.
    pub(crate) fn commit_verified(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        if state.observation.pending_artifact.is_empty()
            || state.observation.pending_version.is_empty()
        {
            return Err(self.recovery_failed(
                bus,
                "refusing to commit: the install record holds no pending artifact identity",
            ));
        }
        // A commit that could not be *issued* is an honest failure; with the
        // gate on, the gate owns the rollback, and a commit that was
        // issued but did not land never rolls back.
        if let Err(e) = dev.commit(&state.observation.pending_version) {
            return Err(self.recovery_failed(bus, &format!("commit pending update: {e}")));
        }

        let verified = dev.observe_install().map_err(|e| {
            self.recovery_failed(bus, &format!("verify the committed install record: {e}"))
        })?;
        self.require_commit_landed(bus, &verified, &state.observation.pending_artifact)?;
        self.publish_installed_version(bus, &state.observation.pending_version);
        log::info!(
            "OTA {} commit verified against running artifact",
            self.cfg.component.wire()
        );
        // The committed slot is now the running one, so promote the persisted
        // `source.zhr.pending` (surviving reboot) to `source.zhr`, falling back
        // to any in-memory pending header.
        let index = self.cfg.index_path();
        match crate::sourceindex::promote_pending_at(&index) {
            Ok(true) => {
                self.pending_index = None;
                log::info!("OTA source index promoted on commit: {}", index.display());
            }
            Ok(false) => {
                if let Some(header) = self.pending_index.take() {
                    match crate::sourceindex::store_at(&index, &header) {
                        Ok(()) => log::info!("OTA source index stored: {}", index.display()),
                        Err(e) => log::warn!("OTA source index not stored: {e}"),
                    }
                }
            }
            Err(e) => {
                log::warn!("OTA source index promote failed: {e}");
                if let Some(header) = self.pending_index.take() {
                    let _ = crate::sourceindex::store_at(&index, &header);
                }
            }
        }
        self.prune_quarantine_for(&state.observation.pending_version);
        if self.cfg.component == Component::Mdb {
            let _ = crate::dbcstate::clear(&self.activation_attempt_path);
        }
        match self.finish_verified_update(bus, &state.observation.pending_artifact) {
            Ok(()) => {
                self.pending_finish = None;
                Ok(())
            }
            Err(e) => {
                // Commit has already landed in U-Boot and `install-state`.
                // Remember the committed artifact so `advance_work()` retries
                // the bus closeout once the broker/bridge reconnects.
                self.pending_finish = Some(state.observation.pending_artifact.clone());
                Err(self.recovery_failed(bus, &e))
            }
        }
    }

    /// The commit's post-conditions: nothing pending, no standalone state left,
    /// and the committed artifact is exactly the one verified as running.
    fn require_commit_landed(
        &mut self,
        bus: &mut dyn Bus,
        verified: &UpdateObservation,
        pending_artifact: &str,
    ) -> Result<(), String> {
        if verified.phase != UpdatePhase::NoUpdate
            || !verified.pending_artifact.is_empty()
            || verified.committed_artifact != pending_artifact
        {
            return Err(self.recovery_failed(
                bus,
                &format!(
                    "commit verification failed: pending={:?} committed={:?} phase={:?}",
                    verified.pending_artifact, verified.committed_artifact, verified.phase
                ),
            ));
        }
        Ok(())
    }

    /// Finalize a verified commit in crash-recoverable order — do not rearrange:
    ///
    /// 1. DBC: record `completion-pending:dbc` **before** any status change, so
    ///    every later step is crash-recoverable;
    /// 2. publish idle;
    /// 3. MDB: stop (idle is the whole finish);
    /// 4. DBC: push `complete-dbc`;
    /// 5. DBC: clear the activation attempt through [`crate::dbcstate`];
    /// 6. DBC: clear `completion-pending:dbc`.
    ///
    /// Every step returns its error instead of swallowing it, so a failure at
    /// 2/4/5/6 leaves the record set for the startup repair.
    pub(super) fn finish_verified_update(
        &mut self,
        bus: &mut dyn Bus,
        committed_artifact: &str,
    ) -> Result<(), String> {
        let completion = field(F_COMPLETION_PENDING, Component::Dbc);
        if self.cfg.component == Component::Dbc {
            lifecycle_step(
                bus.state_push(
                    StateKey::Ota,
                    &[(
                        completion.clone(),
                        Val::Text(committed_artifact.to_string()),
                    )],
                ),
                "persist DBC lifecycle completion",
            )?;
        }
        lifecycle_step(self.reporter.set_idle(bus), "publish committed update")?;
        if self.cfg.component != Component::Dbc {
            return Ok(());
        }
        lifecycle_step(
            bus.queue_send(Q_UPDATE, b"complete-dbc").map(|_| ()),
            "complete DBC update lifecycle",
        )?;
        lifecycle_step(
            crate::dbcstate::clear(&self.activation_attempt_path).map_err(|e| e.to_string()),
            "clear DBC activation attempt",
        )?;
        lifecycle_step(
            bus.state_push(StateKey::Ota, &[(completion, Val::Text(String::new()))]),
            "clear DBC lifecycle completion",
        )?;
        Ok(())
    }

    /// Publish `recovery-failed` and return the message as the caller's error.
    /// No idle, no `complete-dbc`, no attempt/record clear.
    pub(crate) fn recovery_failed(&mut self, bus: &mut dyn Bus, message: &str) -> String {
        self.fail(bus, "recovery-failed", message);
        message.to_string()
    }
}

/// One step of the commit-finish sequence: its message names the step, so a
/// failure leaves the record set and says which step it was.
fn lifecycle_step<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what}: {e}"))
}
