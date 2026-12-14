//! Channel update checks, staged-drop discovery, channel previews, and delta
//! backend availability probing.

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use super::helpers::{
    artifact_path, filename, is_version_newer, sibling_zck, validate_release_tag,
};
use super::{Phase, Service, CLOCK_RETRY_MS, CLOCK_SYNC_WAIT_MS};
use crate::bus::{setting_last_check_time, Bus};
use crate::config::{effective_channel, effective_releases_url, Channel, Method};
use crate::device::{Release, UpdateTransport};
use crate::range::backends::{self, ble, cdn::zck_url, peer, Availability};
use crate::status::{PREVIEW_ERROR, PREVIEW_READY, PREVIEW_UNAVAILABLE};
use crate::swupdate::SourceKind;

impl Service {
    /// Channel resolution — settings override, then CLI, then inferred from
    /// the installed version.
    pub fn resolved_channel(&self) -> Option<Channel> {
        effective_channel(&self.live, self.cfg.channel, &self.installed)
    }

    pub(super) fn check_for_updates(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        self.refresh_installed(bus, dev);
        if self.phase != Phase::Idle || self.gate_window_open() {
            // Another operation owns the service: a check waiting for the
            // clock is dropped, not resumed after it.
            self.check_retry_at = None;
            self.clock_wait_until = None;
            // While MDB is waiting to reboot (on a settled boot), a check-now
            // can still preflight and wake the DBC without touching MDB's phase.
            if self.cfg.component == crate::config::Component::Mdb
                && self.phase == Phase::PendingReboot
                && !self.gate_window_open()
            {
                self.check_dbc_only(bus, dev);
            }
            return;
        }
        self.check_for_updates_decision(bus, dev);
    }

    /// Put the current check off until the clock is trustworthy, bounded by
    /// [`CLOCK_SYNC_WAIT_MS`] from the first deferral. Returns `false` once the
    /// wait is used up: the caller goes ahead (and reports what happens).
    fn defer_check_for_clock(&mut self, why: &str) -> bool {
        let component = self.cfg.component.wire();
        let deadline = match self.clock_wait_until {
            Some(deadline) => deadline,
            None => {
                let deadline = self.now.saturating_add(CLOCK_SYNC_WAIT_MS);
                self.clock_wait_until = Some(deadline);
                log::info!(
                    "OTA {component} check waiting up to {}s for the clock: {why}",
                    CLOCK_SYNC_WAIT_MS / 1000
                );
                deadline
            }
        };
        if self.now >= deadline {
            log::warn!(
                "OTA {component} clock still not trustworthy after {}s ({why}); not waiting longer",
                CLOCK_SYNC_WAIT_MS / 1000
            );
            self.check_retry_at = None;
            return false;
        }
        self.check_retry_at = Some(self.now.saturating_add(CLOCK_RETRY_MS).min(deadline));
        true
    }

    fn check_for_updates_decision(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        let Some(channel) = self.resolved_channel() else {
            return;
        };
        if !dev.clock_synced() && self.defer_check_for_clock("not synchronised yet") {
            return;
        }
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));
        let index = match dev.release_index() {
            Ok(i) => i,
            Err(e) => {
                if e.is_certificate_not_valid_yet()
                    && self.defer_check_for_clock("server certificate not valid yet")
                {
                    return;
                }
                self.clock_wait_until = None;
                self.fail(bus, e.download_code(), &format!("release index: {e}"));
                return;
            }
        };
        self.clock_wait_until = None;
        self.check_retry_at = None;
        self.stamp_last_check(bus);
        self.orchestrate_dbc(bus, &index);
        let Some(release) = index.latest_for(channel.wire()).cloned() else {
            // No release carried for the channel is not an update.
            let _ = self.reporter.set_idle(bus);
            return;
        };
        if !self.variant.is_empty()
            && !release.variant.is_empty()
            && !crate::http::variant_matches(&release.variant, &self.variant)
        {
            // A release built for another variant is not a candidate.
            let _ = self.reporter.set_idle(bus);
            return;
        }
        if let Err(e) = validate_release_tag(&release.tag, channel) {
            self.fail(bus, "invalid-release-tag", &e);
            return;
        }
        if !is_version_newer(&release.tag, &self.installed, channel) {
            let _ = self.reporter.set_idle(bus);
            return;
        }
        let candidate_artifact = if release.asset_name.is_empty() {
            format!("{}.swu", release.tag)
        } else {
            release.asset_name.clone()
        };
        match self.gate_store.quarantined(&candidate_artifact) {
            Ok(true) => {
                log::warn!(
                    "OTA {} skipping quarantined release {}",
                    self.cfg.component.wire(),
                    candidate_artifact
                );
                let _ = self.reporter.set_idle(bus);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                self.fail(
                    bus,
                    "recovery-failed",
                    &format!("cannot read commit gate quarantine: {e}"),
                );
                return;
            }
        }
        self.begin_release_download(bus, dev, &release);
    }

    /// One release, one SWU, one install: the delta SWU whose image bytes the
    /// loopback range server fetches. There is no full-image fallback — any
    /// installed version can move to any release in one step and nothing is
    /// staged in between.
    fn begin_release_download(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        release: &Release,
    ) {
        // The delta's byte source is the published `.zck` alongside the SWU.
        self.zck_url = zck_url(&release.asset_url).unwrap_or_default();
        // The plan needs a delta asset and a source. There is no full-image
        // fallback: a release that cannot be installed as a delta is refused
        // before a byte is fetched.
        self.method = Method::Delta;
        self.source = SourceKind::Cdn;
        let availability = if self.range_blocked {
            // No loopback server in this boot is no range capability for any
            // backend, so the plan must not pick a delta at all.
            Availability::default()
        } else {
            self.availability(bus, &release.tag)
        };
        let inputs = backends::Inputs {
            delta_published: !self.zck_url.is_empty(),
            availability,
            tag: release.tag.clone(),
            image_size: None,
            zck_sha256: None,
        };
        match backends::plan(&inputs) {
            Ok(backend) => self.source = backend.kind(),
            Err(refusal) => {
                self.fail(bus, "download-failed", &refusal.to_string());
                return;
            }
        }
        self.target = Some(release.tag.clone());
        let _ = self
            .reporter
            .set_downloading(bus, &release.tag, Method::Delta.wire());
        let artifact = artifact_path(&self.cfg.dir(), &release.asset_name, &release.tag);
        self.dl_manual = false;
        // The channel index carries the SWU's expected digest; the download
        // verifies it before `swupdate` is ever invoked.
        self.pending_checksum = release.sha256_ref();
        self.hold(bus, "download");
        self.start_download(bus, dev, &release.asset_url, &artifact);
    }

    /// What the vehicle can offer as a delta source right now.
    fn availability(&self, bus: &mut dyn Bus, tag: &str) -> Availability {
        Availability {
            ble: self.ble_session(bus, tag),
            cdn: !self.zck_url.is_empty(),
            peer: self.range.as_ref().is_some_and(|backend| backend.peer)
                && peer::allowed(self.cfg.component, peer::MDB_LINK_HOST, self.dbc_updating)
                    .is_ok(),
        }
    }

    /// The open phone range session for `tag`, from the `ota` hash the phone link writes.
    pub(super) fn ble_session(&self, bus: &mut dyn Bus, tag: &str) -> Option<ble::Session> {
        let hash = bus.state_get(StateKey::Ota).ok()?;
        let session = ble::Session::from_fields(self.cfg.component, &hash)?;
        session.matches(tag, None, None).then_some(session)
    }

    // --------------------------------------------------------- staged updates

    /// Handle `apply-staged-updates`: discover what was staged in this
    /// component's dir, refuse an ambiguous set whole, and install at most
    /// one SWU through the shared install tail.
    ///
    /// Refused **silently** (no status write) while an update is in flight or
    /// the commit gate is evaluating a pending rootfs: a refusal here must not
    /// look like a failed image to the gate.
    pub(crate) fn apply_staged_updates(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
    ) {
        if self.phase != Phase::Idle || self.gate_window_open() {
            return;
        }
        self.apply_staged_updates_owned(bus, dev);
    }

    fn apply_staged_updates_owned(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        let dir = self.cfg.dir();
        let swus = match dev.list_staged(&dir) {
            Ok(found) => found,
            Err(e) => {
                let err = crate::staged::StagedError::ReadFailed(format!(
                    "cannot read staged updates in {dir}: {e}"
                ));
                self.staged_refusal(bus, err.code(), &err.to_string());
                return;
            }
        };
        // The running version is read at decision time, not trusted from
        // startup: the answer has to describe the image that is running now.
        self.refresh_installed(bus, dev);
        let running = self.installed.trim().to_string();
        if running.is_empty() {
            self.staged_refusal(
                bus,
                "no-running-version",
                &format!(
                    "cannot determine the running {} version",
                    self.cfg.component.wire()
                ),
            );
            return;
        }
        let plan = match crate::staged::plan(&running, &swus) {
            Ok(plan) => plan,
            Err(e) => {
                self.staged_refusal(bus, e.code(), &e.to_string());
                return;
            }
        };
        match plan {
            crate::staged::StagedPlan::Noop => {
                // Terminal, not idle: a staged install is final either way.
                let _ = self.reporter.set_staged_noop(bus);
            }
            crate::staged::StagedPlan::Full { artifact, version } => {
                let artifact_name = filename(&artifact);
                match self.gate_store.quarantined(artifact_name) {
                    Ok(true) => {
                        self.staged_refusal(
                            bus,
                            "staged-updates-refused",
                            &format!("refusing to install quarantined artifact {artifact_name}"),
                        );
                        return;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        self.staged_refusal(
                            bus,
                            "staged-read-failed",
                            &format!("cannot read commit gate quarantine: {e}"),
                        );
                        return;
                    }
                }
                self.zck_url.clear();
                self.local_zck = None;
                if let Some(zck) = sibling_zck(&artifact) {
                    self.method = Method::Delta;
                    self.source = SourceKind::LocalFile;
                    self.local_zck = Some(std::path::PathBuf::from(zck));
                } else if crate::sourceindex::is_delta_swu(std::path::Path::new(&artifact)) {
                    self.method = Method::Delta;
                    self.source = self.delta_source_for_local_swu(bus, &version);
                } else {
                    self.method = Method::Full;
                    self.source = SourceKind::LocalFile;
                }
                self.target = Some(version.clone());
                let _ = self
                    .reporter
                    .set_downloading(bus, &version, self.method.wire());
                // A staged drop is a manual push: the MDB reboots as soon as
                // the vehicle is in `stand-by`, without the channel dwell.
                self.install_artifact(bus, dev, &artifact, Some(version), true);
                self.local_zck = None;
            }
        }
    }

    /// Publish a staged-drop refusal. Nothing was installed,
    /// so the status carries the code and the detail, not a lifecycle reset.
    fn staged_refusal(&mut self, bus: &mut dyn Bus, code: &str, detail: &str) {
        self.error = Some((code.to_string(), detail.to_string()));
        let _ = self.reporter.set_error(bus, code, detail);
    }

    /// Preview a channel switch: answer what a switch to `channel` would
    /// fetch, writing only `preview-*` fields — never `status` or the update
    /// machine. Every early return publishes an explicit terminal preview
    /// status instead of leaving the last answer (or a forever-`checking`
    /// one) in place.
    pub(super) fn preview_channel(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        channel: &str,
    ) {
        let Some(parsed) = Channel::parse(channel) else {
            // Echo the raw channel back for an invalid request.
            let _ = self
                .reporter
                .set_preview_result(bus, channel, PREVIEW_ERROR, "", 0, "", None);
            return;
        };
        let _ = self.reporter.set_preview_checking(bus, parsed.wire());
        // The preview answers against the installed fact, not a stale one.
        self.refresh_installed(bus, dev);
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));

        let index = match dev.release_index() {
            Ok(index) => index,
            Err(e) => {
                eprintln!(
                    "scootie-update: preview for {} failed to fetch the release index: {e}",
                    self.cfg.component.wire()
                );
                let _ = self.reporter.set_preview_result(
                    bus,
                    parsed.wire(),
                    PREVIEW_ERROR,
                    "",
                    0,
                    "",
                    None,
                );
                return;
            }
        };
        let Some(release) = index.latest_for(parsed.wire()).cloned() else {
            let _ = self.reporter.set_preview_result(
                bus,
                parsed.wire(),
                PREVIEW_UNAVAILABLE,
                "",
                0,
                "",
                None,
            );
            return;
        };
        // A release built for another variant is nothing to switch to, not an
        // error the UI should retry.
        if !self.variant.is_empty()
            && !release.variant.is_empty()
            && !crate::http::variant_matches(&release.variant, &self.variant)
        {
            let _ = self.reporter.set_preview_result(
                bus,
                parsed.wire(),
                PREVIEW_UNAVAILABLE,
                "",
                0,
                "",
                None,
            );
            return;
        }
        if validate_release_tag(&release.tag, parsed).is_err() {
            let _ = self.reporter.set_preview_result(
                bus,
                parsed.wire(),
                PREVIEW_ERROR,
                "",
                0,
                "",
                None,
            );
            return;
        }
        let (method, download_size) = self.preview_plan(parsed, &release);
        let _ = self.reporter.set_preview_result(
            bus,
            parsed.wire(),
            PREVIEW_READY,
            &release.tag,
            release.size,
            method,
            download_size,
        );
    }

    /// Decide the full/delta download plan a preview reports, without
    /// starting a download. `method` is empty when the plan cannot be
    /// determined; `None` bytes means the index carries no plan size.
    fn preview_plan(&self, channel: Channel, release: &Release) -> (&'static str, Option<u64>) {
        let full = Some(release.size);
        // No usable artifact size: the plan is unknown, not "full of 0 bytes".
        if release.size == 0 {
            return ("", None);
        }
        if !is_version_newer(&release.tag, &self.installed, channel) {
            return ("none", Some(0));
        }
        // A switch away from the configured channel always fetches the full
        // image: a delta SWU is built against the running channel's slot.
        if self.resolved_channel() != Some(channel) {
            return ("full", full);
        }
        // The release's own SWU is the delta install; the index does not carry
        // its download size, so the estimate is left absent rather than guessed.
        ("delta", None)
    }

    fn stamp_last_check(&self, bus: &mut dyn Bus) {
        let _ = bus.state_push(
            StateKey::Settings,
            &[(
                setting_last_check_time(self.cfg.component),
                Val::Text(self.now.to_string()),
            )],
        );
    }
}
