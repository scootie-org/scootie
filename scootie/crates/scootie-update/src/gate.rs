//! The commit gate: probes, floor, deadline, marker, rollback-stuck.
//!
//! A pending staged `.swu` — already written into the inactive slot and booted
//! as the trial — is committed only after the platform proves it is healthy,
//! and rolled back when it does not. The gate is the *decision* maker; the
//! commit itself updates the install record and the rollback rewrites
//! `mender_boot_part` back to the committed slot so the bootloader boots it.
//!
//! The gate never guesses: the probes come from [`UpdateTransport::probe_gate`]
//! (s6/bus reads on target, scripted in the harness), the clock is the service's
//! virtual clock, and every decision is persisted first in
//! [`crate::commitgate`] so the next boot can tell an unlanded rollback from a
//! fresh attempt.
//!
//! ```text
//! start ──► reconcile: marker? ──► no  ──► gate disabled? ──► ordinary recovery
//!                          │                    └─ enabled ─► open window (floor, probes)
//!                          └─ yes ─► same artifact/boot? ─► resume (deadline preserved)
//!                                    boot changed + rollback attempted ─► rollback-stuck
//!                                    boot changed + running==committed ─► the bootloader reverted
//! ```
//!
//! The window is evaluated every [`TICK_MS`] of the service clock. The deadline
//! is measured on `waiting` (component-up time), never on the wall clock, so
//! powered-off time does not count against an update.

use crate::bus::Bus;

use crate::bus::{CMD_REBOOT, Q_POWER};
use crate::commitgate::{Marker, VERDICT_ROLLED_BACK, VERDICT_WAITING};
use crate::config::{effective_commit_gate, Component};
use crate::device::{same_version, UpdateState, UpdateTransport};
use crate::service::Service;

/// How often the gate re-evaluates its probes. The window is
/// tens of minutes, so this only bounds how quickly a passing system commits
/// and how quickly a failing one is caught.
pub const TICK_MS: u64 = 15_000;

/// Maximum number of trial boots allowed for one commit-gate attempt before
/// forcing a rollback. Matches U-Boot's `bootlimit` safety envelope so a
/// crash-looping trial image cannot stall rollback forever.
pub const MAX_TRIAL_BOOTS: u32 = 3;

/// Boot-counter hold runner, injected so the call is observable without running
/// `fw_setenv`. Failure is never fatal: the gate's deadline still bounds the
/// attempt.
pub type BootCountHold = Box<dyn FnMut() -> Result<(), String>>;

/// Reset U-Boot's boot counter (`fw_setenv bootcount 0`). U-Boot reverts an
/// uncommitted slot once `bootcount` passes `bootlimit`; a window runs for
/// minutes and may span a reboot, so every boot joining it starts the count
/// again.
pub fn fw_setenv_bootcount() -> Result<(), String> {
    let out = std::process::Command::new("fw_setenv")
        .args(["bootcount", "0"])
        .output()
        .map_err(|e| format!("fw_setenv bootcount 0: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "fw_setenv bootcount 0: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// Probe names. Stable strings: a timeout publishes the name of the probe that
// never became true, and those messages are read after the fact. The order is
// the priority order for reporting, and the floor is first: a boot that is
// still assembling itself is never judged.
pub const PROBE_UPTIME: &str = "uptime";
pub const PROBE_SUPERVISOR: &str = "supervisor";
pub const PROBE_BUS: &str = "bus";
pub const PROBE_SERVICES: &str = "services";
pub const PROBE_VEHICLE: &str = "vehicle";
pub const PROBE_POWER_MANAGER: &str = "power-manager";
pub const PROBE_OTA_STATUS: &str = "ota-status";

/// The canonical probe priority order a transport must report in.
pub const PROBE_ORDER: [&str; 7] = [
    PROBE_UPTIME,
    PROBE_SUPERVISOR,
    PROBE_BUS,
    PROBE_SERVICES,
    PROBE_VEHICLE,
    PROBE_POWER_MANAGER,
    PROBE_OTA_STATUS,
];

// Error codes published to the `ota` error stream by the gate.
pub const ERROR_ROLLBACK: &str = "commit-gate-rollback";
pub const ERROR_STUCK: &str = "commit-gate-stuck";
pub const ERROR_HELD: &str = "commit-gate-held";

// Gate verdicts, published in `ota[commit-gate:<component>]`.
pub const VERDICT_COMMITTED: &str = "committed";
pub const VERDICT_ABANDONED: &str = "abandoned";
pub const VERDICT_ROLLBACK_STUCK: &str = "rollback-stuck";
pub const VERDICT_DISABLED: &str = "disabled-runtime";

/// One open window. `next_tick_ms` is the service clock instant the next
/// evaluation is due; holding the marker in memory keeps a busy tick from
/// re-reading persistent storage. `bootcount_held` records whether this boot
/// has already survived at least one stability tick (`>= TICK_MS`) and reset
/// U-Boot's `bootcount`.
#[derive(Clone, Debug)]
pub struct Window {
    pub marker: Marker,
    pub next_tick_ms: u64,
    pub bootcount_held: bool,
}

impl Service {
    /// Whether the gate is evaluating a pending artifact right now. While it is,
    /// no install may start on top of that artifact and no boot write may run
    /// (the rootfs is unsettled anyway).
    pub fn gate_window_open(&self) -> bool {
        self.gate.is_some()
    }

    /// Whether the gate owns a pending commit right now. The channel default
    /// applies when the CLI did not pin it.
    pub fn gate_enabled(&self) -> bool {
        effective_commit_gate(&self.cfg, self.resolved_channel())
    }

    /// Drop quarantined entries on the same channel whose version is at or
    /// below `running_version` — they can never become an install target again.
    /// Entries from other channels or with unrecognized version tags are kept.
    pub(crate) fn prune_quarantine_for(&self, running_version: &str) {
        let Some(channel) = crate::config::infer_channel_from_version(running_version) else {
            return;
        };
        let running = running_version.trim();
        if running.is_empty() {
            return;
        }
        if let Err(e) = self.gate_store.prune_quarantine(|artifact| {
            let version = crate::version::version_from_asset_name(artifact);
            let Some(entry_channel) = crate::config::infer_channel_from_version(&version) else {
                return true;
            };
            if entry_channel != channel {
                return true;
            }
            crate::service::is_version_newer(&version, running, channel)
        }) {
            log::warn!(
                "OTA {} commit-gate quarantine prune failed: {e}",
                self.cfg.component.wire()
            );
        }
    }

    /// Reset U-Boot's boot counter when a boot joins the window.
    /// One log line on failure and nothing else — a window that cannot
    /// be held is still a window, and its own deadline bounds the attempt.
    fn hold_trial_boot(&mut self) {
        if let Err(e) = (self.boot_count_hold)() {
            eprintln!("commit gate cannot hold the trial boot: {e}");
        }
    }

    /// Startup reconciliation: compare the durable install record against
    /// the running system, deciding who owns a commit that is owed — the
    /// gate, or the ordinary immediate-commit path.
    pub(crate) fn reconcile_pending_update(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
    ) {
        let enabled = self.gate_enabled();
        let marker = match self.gate_store.load() {
            Ok(marker) => marker,
            Err(e) => {
                let _ = self.recovery_failed(bus, &format!("read commit gate marker: {e}"));
                return;
            }
        };
        if marker.is_none() && !enabled {
            // Nothing to settle and nothing to open: the ordinary path owns this
            // commit, exactly as it did before the gate existed.
            self.recover_pending(bus, dev);
            return;
        }

        let state = match dev.update_state() {
            Ok(state) => state,
            Err(e) => {
                let _ = self.recovery_failed(bus, &format!("observe install state: {e}"));
                return;
            }
        };
        let observation = &state.observation;

        let Some(mut marker) = marker else {
            self.open_commit_gate(bus, dev, &state);
            return;
        };

        if marker.artifact != observation.pending_artifact {
            // The install record no longer holds the artifact this marker is
            // about. Leaving it would make the next boot read its boot ID as
            // evidence about an unrelated artifact.
            if let Err(e) = self.gate_store.clear() {
                let _ = self.recovery_failed(bus, &format!("clear stale commit gate marker: {e}"));
                return;
            }
            self.recover_pending(bus, dev);
            return;
        }

        let boot_id = match dev.read_boot_id() {
            Ok(boot_id) => boot_id,
            Err(e) => {
                let _ = self.recovery_failed(bus, &format!("read boot ID: {e}"));
                return;
            }
        };

        if marker.boot_id != boot_id {
            if !observation.committed_version.is_empty()
                && same_version(&state.running_version, &observation.committed_version)
            {
                self.finalize_reverted_gate(bus, dev, marker);
                return;
            }
            if marker.rollback_attempted {
                self.finalize_stuck_gate(
                    bus,
                    dev,
                    marker,
                    "the image is still running after a requested rollback",
                );
                return;
            }
            // A reboot while the window is open is a power cycle or a crash.
            // Count the boot attempt and charge a crash-penalty tick so a
            // rapid crash loop cannot extend the deadline or neutralize
            // U-Boot's bootlimit counter.
            marker.boot_id = boot_id;
            marker.boot_attempts = marker.boot_attempts.saturating_add(1);
            marker.waiting_ms = marker.waiting_ms.saturating_add(TICK_MS);
            marker.updated_at_ms = self.now();
            if let Err(e) = self.gate_store.save(&marker) {
                let _ = self
                    .recovery_failed(bus, &format!("record the rebooted commit gate window: {e}"));
                return;
            }
            if marker.boot_attempts > MAX_TRIAL_BOOTS {
                let reason = format!(
                    "trial boot exceeded max attempts ({}/{})",
                    marker.boot_attempts, MAX_TRIAL_BOOTS
                );
                self.gate_rollback(bus, dev, marker, &reason);
                return;
            }
            if marker.waiting_ms >= self.cfg.commit_gate_deadline_ms {
                let reason = format!(
                    "no health verdict within {}s after reboot",
                    self.cfg.commit_gate_deadline_ms / 1000
                );
                self.gate_rollback(bus, dev, marker, &reason);
                return;
            }
        }

        if !same_version(&state.running_version, &observation.pending_version) {
            // Same boot, committed slot: the reboot for this activation never
            // happened. That decision belongs to the ordinary recovery path.
            if let Err(e) = self.gate_store.clear() {
                let _ =
                    self.recovery_failed(bus, &format!("clear unarmed commit gate marker: {e}"));
                return;
            }
            self.recover_pending(bus, dev);
            return;
        }

        // Resume: the process restarted, or the component rebooted, inside the
        // window. The deadline still runs from the time already waited, so a
        // restart cannot extend it.
        if self.cfg.component == Component::Mdb {
            self.hold(bus, "commit-gate");
        }
        let deadline = self.deadline_ms(&marker);
        self.publish_gate_waiting(bus, deadline, "");
        self.gate = Some(Window {
            marker,
            next_tick_ms: self.now().saturating_add(TICK_MS),
            bootcount_held: false,
        });
        self.gate_step(bus, dev);
    }

    /// Open a commit-gate window when the gate is enabled and the pending
    /// artifact is the one running.
    fn open_commit_gate(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) {
        let observation = &state.observation;
        if !state.needs_commit() || observation.pending_artifact.is_empty() {
            self.recover_pending(bus, dev);
            return;
        }
        match self.gate_store.quarantined(&observation.pending_artifact) {
            Ok(true) => {
                // An artifact an earlier window rejected is never earned again,
                // whether or not the record still holds it: reinstalling it
                // would reproduce exactly the image that failed.
                let reason = format!(
                    "refusing to gate {}: the artifact was rejected by an earlier window",
                    observation.pending_artifact
                );
                self.gate_hold(bus, dev, None, &reason, ERROR_HELD);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                self.gate_hold(
                    bus,
                    dev,
                    None,
                    &format!("cannot read the commit gate quarantine: {e}"),
                    ERROR_HELD,
                );
                return;
            }
        }
        let boot_id = match dev.read_boot_id() {
            Ok(boot_id) => boot_id,
            Err(e) => {
                self.gate_hold(
                    bus,
                    dev,
                    None,
                    &format!("cannot open the commit gate: read boot ID: {e}"),
                    ERROR_HELD,
                );
                return;
            }
        };
        let marker = Marker {
            artifact: observation.pending_artifact.clone(),
            pending_version: observation.pending_version.clone(),
            boot_id,
            boot_attempts: 1,
            first_seen_ms: self.now(),
            waiting_ms: 0,
            rollback_attempted: false,
            probes: Default::default(),
            verdict: VERDICT_WAITING.to_string(),
            reason: String::new(),
            updated_at_ms: self.now(),
        };
        if let Err(e) = self.gate_store.save(&marker) {
            // Without a marker the verdict cannot be recorded, and the next boot
            // could not tell an unlanded rollback from a fresh attempt. Hold the
            // pending state and report rather than risk a reboot loop.
            self.gate_hold(
                bus,
                dev,
                Some(marker),
                &format!("cannot open the commit gate: {e}"),
                ERROR_HELD,
            );
            return;
        }
        if self.cfg.component == Component::Mdb {
            self.hold(bus, "commit-gate");
        }
        self.publish_gate_waiting(bus, self.deadline_ms(&marker), "");
        self.gate = Some(Window {
            marker,
            next_tick_ms: self.now().saturating_add(TICK_MS),
            bootcount_held: false,
        });
        self.gate_step(bus, dev);
    }

    /// The service-clock instant the window runs out of evaluating time.
    fn deadline_ms(&self, marker: &Marker) -> u64 {
        let deadline = self.cfg.commit_gate_deadline_ms;
        self.now()
            .saturating_add(deadline.saturating_sub(marker.waiting_ms))
    }

    /// One tick: accrue the waiting time and evaluate. At most **one** tick is
    /// accrued per advance, and the next is due 15 s from now: `waiting` is time
    /// the gate actually observed the component up, so a long gap with the
    /// service not running (powered off, suspended, a stalled process) never
    /// counts against the update's deadline.
    pub(crate) fn advance_commit_gate(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        let Some(mut window) = self.gate.take() else {
            return;
        };
        if self.now() < window.next_tick_ms {
            self.gate = Some(window);
            return;
        }
        window.next_tick_ms = self.now().saturating_add(TICK_MS);
        window.marker.waiting_ms = window.marker.waiting_ms.saturating_add(TICK_MS);
        window.marker.updated_at_ms = self.now();
        // Only reset U-Boot's trial bootcount after this boot has survived at
        // least one stability tick (>= TICK_MS) and remains within MAX_TRIAL_BOOTS.
        if !window.bootcount_held && window.marker.boot_attempts <= MAX_TRIAL_BOOTS {
            window.bootcount_held = true;
            self.hold_trial_boot();
        }
        // Every tick is persisted: the deadline must survive a restart exactly,
        // not to the nearest minute.
        let _ = self.gate_store.save(&window.marker);
        self.gate = Some(window);
        self.gate_step(bus, dev);
    }

    /// Evaluate the probes once and act on the outcome. The window is
    /// consumed by a verdict and put back while it is still waiting.
    fn gate_step(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        let Some(window) = self.gate.take() else {
            return;
        };
        let mut marker = window.marker;
        let next_tick_ms = window.next_tick_ms;
        let bootcount_held = window.bootcount_held;

        if !self.gate_enabled() {
            // The kill switch was flipped while the window was open. Gating is
            // off, so the commit is owed and nothing is left to wait for.
            self.gate_commit(bus, dev, &mut marker, VERDICT_DISABLED);
            return;
        }

        let probes = match dev.probe_gate(&self.cfg) {
            Ok(probes) => probes,
            Err(e) => {
                let reason = format!("cannot evaluate the commit gate probes: {e}");
                self.gate_hold(bus, dev, Some(marker), &reason, ERROR_HELD);
                return;
            }
        };
        // Write the marker only when the observed probe set changes: the window
        // is persistent storage and the reason a probe changed is what a
        // post-mortem needs. Verdicts are always written.
        let passes: std::collections::BTreeMap<String, bool> = probes
            .iter()
            .map(|probe| (probe.name.clone(), probe.ok))
            .collect();
        if marker.probes != passes {
            marker.probes = passes;
            marker.updated_at_ms = self.now();
            let _ = self.gate_store.save(&marker);
        }

        if let Some((name, detail)) = first_failing_probe(&probes) {
            let failing = format!("{name}: {detail}");
            let deadline = self.deadline_ms(&marker);
            self.publish_gate_waiting(bus, deadline, &failing);
            if marker.waiting_ms >= self.cfg.commit_gate_deadline_ms {
                let reason = format!(
                    "no health verdict within {}s: {failing}",
                    self.cfg.commit_gate_deadline_ms / 1000
                );
                self.gate_rollback(bus, dev, marker, &reason);
                return;
            }
            self.gate = Some(Window {
                marker,
                next_tick_ms,
                bootcount_held,
            });
            return;
        }

        self.gate_commit(bus, dev, &mut marker, VERDICT_COMMITTED);
    }

    /// The probes held: verify the record still holds this artifact and the
    /// running rootfs is the pending release, then earn the commit through
    /// the install record's verified commit.
    fn gate_commit(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        marker: &mut Marker,
        verdict: &str,
    ) {
        let state = match dev.update_state() {
            Ok(state) => state,
            Err(e) => {
                let reason =
                    format!("cannot observe the install record before the gated commit: {e}");
                self.gate_rollback(bus, dev, marker.clone(), &reason);
                return;
            }
        };
        let observation = &state.observation;
        if observation.pending_artifact != marker.artifact {
            // The install record moved on under the gate. Committing now would
            // commit something this gate did not judge; rolling back would
            // revert a decision that is no longer ours to make.
            self.release_hold(bus, "commit-gate");
            let _ = self.gate_store.clear();
            self.publish_gate(
                bus,
                VERDICT_ABANDONED,
                "the install record no longer holds this artifact",
            );
            return;
        }
        if !same_version(&state.running_version, &observation.pending_version) {
            let reason = format!(
                "the running version changed under the gate (running={:?} pending={:?})",
                state.running_version, observation.pending_version
            );
            self.gate_rollback(bus, dev, marker.clone(), &reason);
            return;
        }
        match self.gate_store.quarantined(&marker.artifact) {
            Ok(true) => {
                let reason = format!(
                    "refusing to commit {}: the artifact was rejected by an earlier window",
                    marker.artifact
                );
                self.gate_hold(bus, dev, Some(marker.clone()), &reason, ERROR_HELD);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                let reason = format!("cannot read the commit gate quarantine: {e}");
                self.gate_hold(bus, dev, Some(marker.clone()), &reason, ERROR_HELD);
                return;
            }
        }
        if let Err(e) = self.commit_verified(bus, dev, &state) {
            // If `dev.commit()` and `require_commit_landed()` already succeeded
            // and only the bus publish in `finish_verified_update()` failed,
            // NEVER roll back or quarantine an already-committed release:
            // `advance_work()` will retry the bus closeout once connected.
            if self.has_pending_finish() {
                self.release_hold(bus, "commit-gate");
                let _ = self.gate_store.clear();
                self.set_pending_gate_verdict(verdict);
                return;
            }
            let reason = format!("the gated commit failed: {e}");
            self.gate_rollback(bus, dev, marker.clone(), &reason);
            return;
        }
        self.release_hold(bus, "commit-gate");
        if let Err(e) = self.gate_store.clear() {
            let _ = self.recovery_failed(
                bus,
                &format!(
                    "committed {} but could not clear its marker: {e}",
                    marker.artifact
                ),
            );
            return;
        }
        self.publish_gate(bus, verdict, "");
    }

    /// Fail the gated attempt closed: record the decision so the next boot
    /// can tell an unlanded rollback from a fresh attempt, quarantine the
    /// artifact, revert the boot slot, publish, then request the one reboot
    /// that lands the rollback. If reverting the boot slot fails, hold
    /// instead of rebooting into an unreverted trial slot.
    fn gate_rollback(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        mut marker: Marker,
        reason: &str,
    ) {
        self.release_hold(bus, "commit-gate");
        marker.rollback_attempted = true;
        marker.verdict = VERDICT_ROLLED_BACK.to_string();
        marker.reason = reason.to_string();
        marker.updated_at_ms = self.now();
        if let Err(e) = self.gate_store.save(&marker) {
            let detail = format!("cannot record the rollback attempt: {e}");
            self.gate_hold(bus, dev, Some(marker), &detail, ERROR_HELD);
            return;
        }

        if let Err(e) = self.gate_store.add_quarantine(&marker.artifact) {
            log::error!(
                "OTA {} commit-gate quarantine failed for {}: {e}",
                self.cfg.component.wire(),
                marker.artifact
            );
        }
        crate::sourceindex::clear_pending_at(&self.cfg.index_path());
        if let Err(e) = dev.rollback() {
            log::error!(
                "OTA {} commit-gate rollback failed: {e}",
                self.cfg.component.wire()
            );
            let detail = format!("cannot roll back gated update ({reason}): {e}");
            self.gate_hold(bus, dev, Some(marker), &detail, ERROR_HELD);
            return;
        }
        self.clear_activation_attempt();
        self.fail(bus, ERROR_ROLLBACK, reason);
        self.publish_gate(bus, VERDICT_ROLLED_BACK, reason);
        // Exactly one reboot lands the rollback. `reboot_pushed` keeps the
        // ordinary pending-reboot path from pushing a second one.
        let reboot_ok = if self.cfg.component == Component::Dbc {
            match dev.local_reboot() {
                Some(res) => res.is_ok(),
                None => bus.queue_send(Q_POWER, CMD_REBOOT.as_bytes()).is_ok(),
            }
        } else {
            bus.queue_send(Q_POWER, CMD_REBOOT.as_bytes()).is_ok()
        };
        if reboot_ok {
            self.reboot_pushed = true;
        }
    }

    /// Finalize a bootloader-reverted gate: the bootloader reverted to the
    /// previously committed slot (`mender_boot_part` names the old
    /// collection). The pending record is stale, and nothing else can clear it.
    fn finalize_reverted_gate(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        marker: Marker,
    ) {
        self.release_hold(bus, "commit-gate");
        if let Err(e) = self.gate_store.add_quarantine(&marker.artifact) {
            let _ = self.recovery_failed(
                bus,
                &format!("quarantine reverted artifact {}: {e}", marker.artifact),
            );
            return;
        }
        if let Err(e) = dev.finalize_rollback() {
            let _ = self.recovery_failed(bus, &format!("finalize reverted gate rollback: {e}"));
            return;
        }
        // The running slot is the previous image again, so the cached source
        // index (the header of the image that was installed) no longer
        // describes it. SWUpdate would fail the next delta on the digest
        // mismatch, but dropping the file here keeps that cost off the next
        // install.
        let index = self.cfg.index_path();
        crate::sourceindex::clear_at(&index);
        crate::sourceindex::clear_pending_at(&index);
        self.index_running_slot();
        self.clear_activation_attempt();
        if let Err(e) = self.reporter.set_idle(bus) {
            let _ = self.recovery_failed(bus, &format!("publish reverted gate window: {e}"));
            return;
        }
        if let Err(e) = self.gate_store.clear() {
            let _ = self.recovery_failed(bus, &format!("clear reverted commit gate marker: {e}"));
            return;
        }
        self.publish_gate(
            bus,
            VERDICT_ROLLED_BACK,
            "the bootloader reverted to the committed slot",
        );
    }

    /// End an attempt whose rollback never landed. Rebooting again would
    /// loop, so clear the pending state, keep the artifact out of reinstalls,
    /// and report.
    fn finalize_stuck_gate(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        marker: Marker,
        reason: &str,
    ) {
        self.gate_hold(bus, dev, Some(marker), reason, ERROR_STUCK);
        self.publish_gate(bus, VERDICT_ROLLBACK_STUCK, reason);
    }

    /// The outcome for a rollback that cannot be carried out or recorded, or a
    /// window that cannot be opened: stop, keep the artifact quarantined, and
    /// leave an error status. Never reboots.
    fn gate_hold(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        marker: Option<Marker>,
        reason: &str,
        code: &str,
    ) {
        self.release_hold(bus, "commit-gate");
        if let Some(marker) = marker.as_ref() {
            if let Err(e) = self.gate_store.add_quarantine(&marker.artifact) {
                log::error!(
                    "OTA {} commit-gate hold quarantine failed for {}: {e}",
                    self.cfg.component.wire(),
                    marker.artifact
                );
            }
        }
        crate::sourceindex::clear_pending_at(&self.cfg.index_path());
        if let Err(e) = dev.finalize_rollback() {
            // The record may already be settled; the hold is the decision, not
            // the rollback's exit status.
            log::error!(
                "OTA {} commit-gate finalize_rollback failed while holding: {e}",
                self.cfg.component.wire()
            );
        }
        let _ = self.gate_store.clear();
        self.clear_activation_attempt();
        self.fail(bus, code, reason);
    }

    /// Clear the component's activation-attempt record. The store belongs to
    /// [`crate::dbcstate`]; both MDB and DBC use per-component attempt files so
    /// post-reboot recovery can distinguish a fresh pre-reboot restart from an
    /// already-attempted activation that came back on the committed slot.
    pub(crate) fn clear_activation_attempt(&mut self) {
        let _ = crate::dbcstate::clear(&self.activation_attempt_path);
    }

    fn publish_gate_waiting(&self, bus: &mut dyn Bus, deadline_ms: u64, detail: &str) {
        let reason = if detail.is_empty() {
            "probes not yet evaluated"
        } else {
            detail
        };
        let _ = self
            .reporter
            .set_commit_gate(bus, VERDICT_WAITING, reason, Some(deadline_ms));
    }

    /// Publish a settled verdict with the deadline field cleared.
    pub(crate) fn publish_gate(&self, bus: &mut dyn Bus, state: &str, reason: &str) {
        let _ = self.reporter.set_commit_gate(bus, state, reason, None);
    }
}

/// The canonical probe set, in priority order, for transports that answer the
/// probes from a script (the harness seam) or from a simple observation. `pass`
/// decides one probe; the detail is the probe's own name, which is what a
/// timeout report needs when the reason is not more specific.
pub fn probe_set(pass: impl Fn(&str) -> bool) -> Vec<crate::device::ProbeResult> {
    PROBE_ORDER
        .iter()
        .map(|name| crate::device::ProbeResult {
            name: (*name).to_string(),
            ok: pass(name),
            detail: format!("scripted probe {name}"),
        })
        .collect()
}

/// Return the first probe (in priority order) that did not hold, with its
/// detail.
pub fn first_failing_probe(probes: &[crate::device::ProbeResult]) -> Option<(String, String)> {
    probes
        .iter()
        .find(|probe| !probe.ok)
        .map(|probe| (probe.name.clone(), probe.detail.clone()))
}

#[cfg(test)]
#[path = "../tests/unit/gate.rs"]
mod tests;
