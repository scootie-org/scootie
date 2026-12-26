//! Install execution, loopback/peer delta range serving, background slot
//! indexing, and activation reboot gating.

use scootie_bus::client::Client;

use super::helpers::{
    asset_identity, filename, find_staged_dbc_zck, local_source_path, parse_update_source,
    sibling_swu, sibling_zck,
};
use super::{Phase, Service, STANDBY_REBOOT_MS};
use crate::boot;
use crate::bus::{Bus, CMD_REBOOT, Q_POWER, Q_UPDATE};
use crate::config::{effective_download_budget, effective_dry_run, Component, Method};
use crate::device::UpdateTransport;
use crate::range::backends::{self, ble, peer, DeltaInstall, Trigger};
use crate::status::TransferStats;
use crate::swupdate::SourceKind;

impl Service {
    /// Index the running slot in the background when it has no source index.
    ///
    /// The index an install would otherwise compute has to describe the bytes
    /// the slot actually holds, and only the device can know those: a flash
    /// that writes the slots sparsely leaves the image's zero blocks untouched,
    /// so the slot differs from the published image while the release is the
    /// same. Computing it here keeps that cost off the install path and makes
    /// the index true after every kind of flash.
    ///
    /// It reads one slot and writes ~200 KiB of detached-header scratch on
    /// `/data` (`--header-only`); it never touches the running slot and cannot
    /// race an install, which writes the *inactive* one.
    pub(crate) fn index_running_slot(&self) {
        let component = self.cfg.component;
        let index = self.cfg.index_path();
        if index.is_file() {
            return;
        }
        let mut env = boot::FwEnv;
        let Ok(collection) = boot::booted_collection(&mut env) else {
            log::warn!("OTA source index: the boot environment names no A/B slot");
            return;
        };
        if self
            .indexing_active
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let slot = std::path::PathBuf::from(match collection {
            boot::Collection::Copy1 => "/dev/slot_a",
            boot::Collection::Copy2 => "/dev/slot_b",
        });
        let install_active = self.install_active.clone();
        let indexing_active = self.indexing_active.clone();
        let spawned = std::thread::spawn(move || {
            struct IndexingGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for IndexingGuard {
                fn drop(&mut self) {
                    self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _guard = IndexingGuard(indexing_active);
            let scratch = crate::sourceindex::scratch_path(component);
            match crate::sourceindex::ensure_at(
                crate::sourceindex::INDEX_TOOL,
                &index,
                &scratch,
                &slot,
                &install_active,
            ) {
                Ok(_) => {}
                Err(e) => log::warn!("OTA source index: {e}"),
            }
        });
        let _ = spawned;
    }

    // ------------------------------------------------------------ ota install

    /// `ota install <source>` from the CLI. `<source>` is a local path, a
    /// `file://` URL, or an `http(s)://` URL to a `.zck`/`.swu`; it may carry
    /// a `#sha256=`/`:sha256:` suffix, and an optional second line names the
    /// delta `.swu` that pairs with a `.zck`.
    pub(super) fn ota_install(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        payload: &str,
    ) {
        let (source, swu) = match payload.split_once('\n') {
            Some((source, swu)) => (source.trim(), Some(swu.trim()).filter(|s| !s.is_empty())),
            None => (payload.trim(), None),
        };
        if source.is_empty() {
            self.fail(bus, "invalid-file", "no update source given");
            return;
        }
        self.refresh_installed(bus, dev);
        if self.phase != Phase::Idle || self.gate_window_open() {
            return;
        }
        if source.starts_with("http://") || source.starts_with("https://") {
            // The existing online path: index/asset resolution and the
            // digest checks of a published `.swu`. A remote `.zck` has no
            // local body to serve, so it is refused rather than guessed at.
            let (url, _) = parse_update_source(source);
            if !url.ends_with(".swu") {
                self.fail(
                    bus,
                    "invalid-file",
                    "an http(s) source must be a .swu; a .zck is served from a local file",
                );
                return;
            }
            self.update_from_source(bus, dev, source, false);
            return;
        }
        let (raw, checksum) = parse_update_source(source);
        let path = local_source_path(&raw);
        if path.ends_with(".zck") {
            if !self.verify_local(bus, dev, &path, checksum.as_deref()) {
                return;
            }
            self.local_zck_install(bus, dev, &path, swu);
        } else if path.ends_with(".swu") {
            // A `.swu` beside a `.zck` of the same stem is a delta: its image
            // bytes come from that file through the loopback server. Without
            // one it is installed as published, exactly as before.
            match sibling_zck(&path) {
                Some(zck) => {
                    if !self.verify_local(bus, dev, &path, checksum.as_deref()) {
                        return;
                    }
                    self.local_zck_install(bus, dev, &zck, Some(&path));
                }
                None => {
                    let source = match checksum {
                        Some(checksum) => format!("{path}:{checksum}"),
                        None => path,
                    };
                    self.update_from_source(bus, dev, &source, true);
                }
            }
        } else {
            self.fail(
                bus,
                "invalid-file",
                &format!("unsupported file type: {path} (expected .zck or .swu)"),
            );
        }
    }

    /// Verify a local source's expected digest through the transport (the one
    /// place a digest is ever computed). Returns `true` when it matched or no
    /// digest was given.
    fn verify_local(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        path: &str,
        checksum: Option<&str>,
    ) -> bool {
        let Some(expected) = checksum else {
            return true;
        };
        match dev.verify_sha256(path, expected) {
            Ok(()) => true,
            Err(e) => {
                self.fail(
                    bus,
                    "checksum-mismatch",
                    &format!("Checksum verification failed: {e}"),
                );
                false
            }
        }
    }

    /// Serve one local `.zck` in place: the header gives the plan (the chunk
    /// bodies, never the file size), the range cache says how much of it is
    /// reused, the loopback server answers SWUpdate from the file, and the plan
    /// is what the estimate and the actual transfer are measured against.
    fn local_zck_install(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        zck: &str,
        swu: Option<&str>,
    ) {
        // The header is the identity check on its own: a file that is not a
        // servable delta body is refused before `downloading` is published.
        // The plan itself is read again by the range backend, which is what
        // measures the estimate against the cache.
        let plan = match crate::zckplan::Plan::open(std::path::Path::new(zck)) {
            Ok(plan) => plan,
            Err(e) => {
                let code = if matches!(e, crate::zckplan::PlanError::Io(_)) {
                    "file-not-found"
                } else {
                    "invalid-file"
                };
                self.fail(bus, code, &format!("{zck}: {e}"));
                return;
            }
        };
        if plan.total == 0 {
            self.fail(
                bus,
                "invalid-file",
                &format!("{zck}: the plan carries no bytes"),
            );
            return;
        }
        let Some(swu) = swu.map(str::to_string).or_else(|| sibling_swu(zck)) else {
            self.fail(
                bus,
                "invalid-file",
                &format!("{zck}: no .swu to pair it with"),
            );
            return;
        };
        // Board and tag identity: prefer the `.zck`'s own name, falling back
        // to the paired `.swu` when the `.zck` is named differently. Refuse
        // before installing if neither yields a resolvable identity.
        let Some((board, tag)) = asset_identity(zck).or_else(|| asset_identity(&swu)) else {
            self.fail(
                bus,
                "invalid-file",
                &format!(
                    "{zck}: expected scootie-<board>-<tag>.img.zck, or a .swu naming one \
                     (got {swu})"
                ),
            );
            return;
        };
        if board != self.cfg.component.wire() {
            self.fail(
                bus,
                "board-mismatch",
                &format!(
                    "{zck} is a {board} asset, this service updates {}",
                    self.cfg.component.wire()
                ),
            );
            return;
        }
        // A tag both names carry must agree; when only the `.swu` names one,
        // that tag is the identity.
        if let (Some((_, zck_tag)), Some((_, swu_tag))) =
            (asset_identity(zck), asset_identity(&swu))
        {
            if zck_tag != swu_tag {
                self.fail(
                    bus,
                    "tag-mismatch",
                    &format!("{zck} carries tag {zck_tag}, {swu} carries tag {swu_tag}"),
                );
                return;
            }
        }
        match dev.local_file_size(&swu) {
            Ok(Some(_)) => {}
            Ok(None) => {
                self.fail(
                    bus,
                    "no-staged-swu",
                    &format!(
                        "no staged .swu for {zck}; stage the delta .swu beside it or pass --swu"
                    ),
                );
                return;
            }
            Err(e) => {
                self.fail(
                    bus,
                    "no-staged-swu",
                    &format!("staged .swu not readable: {swu}: {e}"),
                );
                return;
            }
        }
        if self.range.is_none() {
            self.fail(
                bus,
                "range-unavailable",
                "no loopback range server configured; a delta .zck is never installed without one",
            );
            return;
        }
        self.target = Some(tag.clone());
        self.method = Method::Delta;
        self.source = SourceKind::LocalFile;
        self.dl_manual = true;
        let _ = self
            .reporter
            .set_downloading(bus, &tag, Method::Delta.wire());
        self.local_zck = Some(std::path::PathBuf::from(zck));
        self.install_artifact(bus, dev, &swu, Some(tag), true);
        // One operation owns one source; a later install never inherits it.
        self.local_zck = None;
    }

    // --------------------------------------------------------------- install

    /// `SetPreparing` → `SetInstalling` → the SWUpdate install → `SetPendingReboot`
    /// (the shared tail).
    pub(super) fn install_artifact(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        artifact: &str,
        target: Option<String>,
        manual: bool,
    ) {
        // The install tail decides on identity: refresh the running fact first.
        self.refresh_installed(bus, dev);
        let _ = self.reporter.set_preparing(bus);
        // Acquire the install hold before releasing the download hold so the
        // vehicle is never unguarded during the transition.
        self.hold(bus, "install");
        self.release_hold(bus, "download");
        let _ = self.reporter.set_installing(bus);

        // The transfer accounting of this one install. A delta
        // served through the loopback server replaces this with the server's
        // own reused/fetched counters; a full or local install has no plan.
        let downloaded =
            if !self.dl_dest.is_empty() && artifact == self.dl_dest && self.dl_total > 0 {
                (self.dl_done, self.dl_total)
            } else {
                match dev.local_file_size(artifact) {
                    Ok(Some(size)) => (0, size),
                    _ => (0, 0),
                }
            };
        // A new install supersedes whatever header the previous one left for
        // its commit: that slot is about to be replaced.
        self.pending_index = None;
        crate::sourceindex::clear_pending_at(&self.cfg.index_path());
        let mut stats = TransferStats {
            reused: 0,
            fetched: downloaded.0,
            total: downloaded.1,
            source: self.source,
            method: self.method,
        };
        self.dl_url.clear();
        self.dl_dest.clear();
        self.dl_total = 0;
        self.dl_done = 0;

        // The DBC announces its lifecycle so the MDB holds dashboard power.
        let mut dbc_started = false;
        if self.cfg.component == Component::Dbc {
            let _ = bus.queue_send(Q_UPDATE, b"start-dbc");
            dbc_started = true;
            // A fresh install supersedes any activation attempt left behind by
            // an earlier one: a stale marker whose boot ID differs from this
            // boot would make the next startup finalise a bogus rollback before
            // the new activation is even attempted. The operation store owns the record; the install record owns
            // this caller and never touches the file itself.
            if let Err(e) = crate::dbcstate::clear(&self.activation_attempt_path) {
                self.release_hold(bus, "install");
                self.fail(
                    bus,
                    "install-failed",
                    &format!("clear stale DBC activation attempt: {e}"),
                );
                let _ = bus.queue_send(Q_UPDATE, b"complete-dbc");
                return;
            }
        } else {
            // Clear any stale MDB activation attempt before writing the new slot.
            let _ = crate::dbcstate::clear(&self.activation_attempt_path);
        }

        // The delta's image bytes come from the loopback range server, fed by
        // the byte-source precedence; the full SWU is the installer's own file.
        // The idle indexer reads the running slot; an install must not share the
        // device with it. An RAII guard guarantees `install_active` resets to
        // `false` on every return path (including `range_failure`).
        struct ActiveGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.install_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let active_guard = ActiveGuard(std::sync::Arc::clone(&self.install_active));

        let mut range_failure = None;
        let mut range_served = false;
        let installed: Result<(), crate::device::DeviceError> =
            if self.method == Method::Delta && self.range.is_some() {
                match self.serve_delta(bus, dev, artifact, dbc_started) {
                    Ok(served) => {
                        stats = served;
                        range_served = true;
                        Ok(())
                    }
                    Err(failure) => {
                        range_failure = Some(failure);
                        Err(crate::device::DeviceError::InstallFailed(
                            "range plan".to_string(),
                        ))
                    }
                }
            } else {
                dev.install(artifact, self.source)
            };
        drop(active_guard);

        if let Some(failure) = range_failure {
            // Only drop `source.zhr` when SWUpdate actually ran and failed
            // (not on pre-install refusals like missing delta assets, missing
            // BLE/CDN capability, or a CDN without range support), then
            // immediately re-index the running slot in the background so the
            // next attempt doesn't scan inline.
            let pre_install_refusal = matches!(
                failure.trigger,
                Some(
                    Trigger::NoDeltaAssets | Trigger::NoRangeCapability | Trigger::CdnWithoutRange
                )
            );
            let index = self.cfg.index_path();
            if !pre_install_refusal {
                crate::sourceindex::clear_at(&index);
            }
            crate::sourceindex::clear_pending_at(&index);
            self.release_hold(bus, "install");
            if dbc_started {
                let _ = bus.queue_send(Q_UPDATE, b"complete-dbc");
            }
            if let Some(stats) = &failure.stats {
                let _ = self.reporter.set_transfer_stats(bus, stats);
            }
            if let Some(trigger) = failure.trigger {
                log::warn!(
                    "OTA {} delta failed ({}): {}",
                    self.cfg.component.wire(),
                    trigger.wire(),
                    failure.message
                );
            }
            self.fail(bus, "install-failed", &failure.message);
            if !pre_install_refusal {
                self.index_running_slot();
            }
            return;
        }

        match installed {
            Ok(()) => {
                // A committed install of **either** method resets the
                // range cache and its persisted retry budget, so an abandoned
                // delta's failures never refuse the next delta forever. The
                // delta path already reset it inside the server; resetting
                // twice is impossible here (`range_served` is the guard) and a
                // failed install never reaches this arm.
                if !range_served {
                    self.range_install_succeeded();
                }
                // The slot just written is the next delta's source. Its index
                // is the header this install wrote, so persist it as
                // `source.zhr.pending` across reboot and promote it to
                // `source.zhr` once commit proves the new slot is running.
                let header = if self.method == Method::Delta {
                    crate::sourceindex::header_from_swu(std::path::Path::new(artifact))
                } else {
                    Ok(None)
                };
                let index = self.cfg.index_path();
                crate::sourceindex::clear_at(&index);
                match header {
                    Ok(Some(header)) => {
                        if let Err(e) = crate::sourceindex::store_pending_at(&index, &header) {
                            log::warn!("OTA pending source index not stored: {e}");
                        }
                        self.pending_index = Some(header);
                    }
                    Ok(None) => {}
                    Err(e) => log::warn!("OTA source index: {e}"),
                }
                let _ = self.reporter.set_transfer_stats(bus, &stats);
                self.release_hold(bus, "install");
                // The installed version is the target if the install named
                // one, otherwise the version the installer recorded for the
                // pending slot. A pending reboot must publish that identity,
                // not leave a stale or empty claim.
                let installed_version = target.filter(|v| !v.is_empty()).or_else(|| {
                    dev.update_state()
                        .ok()
                        .map(|state| state.observation.pending_version)
                        .filter(|v| !v.is_empty())
                });
                let _ = self
                    .reporter
                    .set_pending_reboot(bus, installed_version.as_deref());
                self.phase = Phase::PendingReboot;
                self.reboot_pushed = false;
                self.reboot_manual = Some(manual);
                // Record the boot that installed this MDB artifact so post-reboot
                // startup can distinguish a same-boot restart from a reboot that
                // already occurred and reverted to the committed slot.
                if self.cfg.component == Component::Mdb {
                    if let Ok(boot_id) = dev.read_boot_id() {
                        if !boot_id.trim().is_empty() {
                            let attempt = crate::dbcstate::ActivationAttempt::new(
                                filename(artifact),
                                boot_id,
                            );
                            let _ = crate::dbcstate::save(&self.activation_attempt_path, &attempt);
                        }
                    }
                }
                // The install is the end of this operation: the reboot trigger
                // (MDB) and the natural power-on (DBC) are not a second one.
                self.busy = false;
                if self.cfg.component == Component::Dbc {
                    let _ = bus.queue_send(Q_UPDATE, b"complete-dbc");
                }
            }
            Err(e) => {
                self.release_hold(bus, "install");
                let index = self.cfg.index_path();
                if self.method == Method::Delta {
                    crate::sourceindex::clear_at(&index);
                }
                crate::sourceindex::clear_pending_at(&index);
                self.fail(bus, e.install_code(), &format!("install: {e}"));
                if self.cfg.component == Component::Dbc {
                    let _ = bus.queue_send(Q_UPDATE, b"complete-dbc");
                }
                if self.method == Method::Delta {
                    self.index_running_slot();
                }
            }
        }
    }

    /// Choose the best source kind for a local delta `.swu` that has no sibling
    /// `.img.zck` on disk (e.g. a BLE handoff or a DBC peer-served install).
    pub(super) fn delta_source_for_local_swu(&self, bus: &mut dyn Bus, tag: &str) -> SourceKind {
        if self.ble_session(bus, tag).is_some() {
            SourceKind::Ble
        } else if self.cfg.component == Component::Dbc {
            SourceKind::Peer
        } else {
            SourceKind::LocalFile
        }
    }

    /// Keep the MDB's DBC peer range listener (`192.168.7.1:9180`, allowing
    /// only `192.168.7.2`) synchronized with `vehicle.dbc-updating`.
    ///
    /// Unlike the MDB's own self-install server, this listener serves ONLY a
    /// staged **DBC** `.img.zck` under `<cache_root>/dbc/`, never an MDB image,
    /// and is torn down as soon as `dbc-updating` clears or on service stop.
    pub(super) fn sync_dbc_peer_server(&mut self) {
        if self.cfg.component != Component::Mdb {
            return;
        }
        if !self.dbc_updating {
            self.stop_dbc_peer_server();
            return;
        }
        if self.dbc_peer_server.is_some() {
            return;
        }
        let Some(range) = self.range.as_ref() else {
            return;
        };
        let Some(bind) = range.link_bind else {
            return;
        };
        let Some(dbc_zck) = find_staged_dbc_zck(&range.cache_root) else {
            return;
        };
        let Ok(allow) = peer::DBC_LINK_HOST.parse::<std::net::IpAddr>() else {
            return;
        };
        let source = match crate::range::FileSource::open(&dbc_zck) {
            Ok(source) => source,
            Err(e) => {
                log::warn!(
                    "OTA mdb peer server: cannot open staged DBC {}: {e}",
                    dbc_zck.display()
                );
                return;
            }
        };
        let plan = crate::zckplan::Plan::read_from(&source).ok();
        let total = crate::range::Source::len(&source);
        let missing = match &plan {
            Some(p) => p.body(),
            None => crate::range::RangeSet::full(total),
        };
        let plan_total = plan.as_ref().map_or(total, |p| p.total);
        let fetch = crate::range::FetchPlan::new(
            std::sync::Arc::new(source),
            Component::Dbc,
            range.cache_root.clone(),
        )
        .with_missing(missing)
        .with_plan_total(plan_total);
        let access = crate::range::LinkAccess { bind, allow };
        match crate::range::RangeServer::bind_peer_only(access, fetch) {
            Ok(server) => {
                log::info!(
                    "OTA mdb serving staged DBC {} to {} on {}",
                    dbc_zck.display(),
                    allow,
                    bind
                );
                self.dbc_peer_server = Some(server);
            }
            Err(e) => {
                log::warn!("OTA mdb peer server bind {bind} failed: {e}");
            }
        }
    }

    pub(super) fn stop_dbc_peer_server(&mut self) {
        if let Some(server) = self.dbc_peer_server.take() {
            server.stop();
            log::info!("OTA mdb stopped DBC peer range server");
        }
    }

    /// Whether the MDB's DBC peer range server is currently bound (tests).
    pub fn dbc_peer_server_addr(&self) -> Option<std::net::SocketAddr> {
        self.dbc_peer_server.as_ref().and_then(|s| s.link_addr())
    }

    /// The one success hook. A committed install clears the range cache
    /// and the persisted retry budget of an abandoned delta; a failure never
    /// calls this.
    fn range_install_succeeded(&self) {
        let Some(range) = self.range.as_ref() else {
            return;
        };
        if let Err(e) = backends::install_succeeded(&range.cache_root, self.cfg.component) {
            log::warn!(
                "OTA {} range cache reset after success: {e}",
                self.cfg.component.wire()
            );
        }
    }

    /// Run one delta install through the loopback range server: the
    /// source follows the byte-source precedence, the cache is `/data/ota`'s per-component
    /// range log, and the budgets are the settings/CLI values of this attempt.
    fn serve_delta(
        &self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        artifact: &str,
        dbc_started: bool,
    ) -> Result<TransferStats, backends::DeltaFailure> {
        let Some(backend) = self.range.clone() else {
            return Err(backends::DeltaFailure {
                trigger: None,
                message: "range backend not configured (delta installs refused)".to_string(),
                stats: None,
            });
        };
        if self.range_blocked {
            // Fail closed: a delta install must never proceed with no server.
            // (The plan already refuses a delta in this boot, so reaching here
            // means the port was lost after startup.)
            return Err(backends::DeltaFailure {
                trigger: None,
                message: format!(
                    "range server unavailable on {} (delta installs refused)",
                    backend.bind
                ),
                stats: None,
            });
        }
        let tag = self.target.clone().unwrap_or_default();
        let session = if self.local_zck.is_some() {
            None
        } else {
            self.ble_session(bus, &tag)
        };
        // On the DBC, `install_artifact` has already sent `start-dbc` (`dbc_started`),
        // so allow the peer backend immediately without racing `vehicle.dbc-updating`
        // latching on the bus.
        let active_dbc_update = self.dbc_updating || dbc_started;
        let peer_url = if self.local_zck.is_none() && backend.peer {
            peer::allowed(self.cfg.component, peer::MDB_LINK_HOST, active_dbc_update).ok()
        } else {
            None
        };
        // Require at least one concrete delta byte source (local `.zck`, open
        // BLE session, CDN `.zck` URL, or MDB peer server).
        if self.local_zck.is_none()
            && self.zck_url.is_empty()
            && session.is_none()
            && peer_url.is_none()
        {
            return Err(backends::DeltaFailure {
                trigger: Some(Trigger::NoRangeCapability),
                message: "no delta byte source available (no local .zck, BLE session, CDN .zck URL, or peer)".to_string(),
                stats: None,
            });
        }
        let mut request =
            DeltaInstall::new(self.cfg.component, self.zck_url.clone(), backend.cache_root);
        if let Some(zck) = &self.local_zck {
            request = request.with_local_zck(zck.clone());
        }
        request.bind = backend.bind;
        request.budget = effective_download_budget(&self.cfg);
        // Never expose an MDB self-install's `.img.zck` on the DBC link address;
        // DBC peer serving is owned exclusively by `self.dbc_peer_server`.
        request.link = None;
        // Reuse the detached zchunk header already inside the staged `.swu`
        // (`slot.ext4`) so BLE/CDN installs don't re-fetch ~90 KiB of header
        // bytes before SWUpdate starts, and pass the active slot's precomputed
        // `source.zhr` so transfer estimates and stats reflect slot reuse.
        request.swu_header = crate::sourceindex::header_from_swu(std::path::Path::new(artifact))
            .ok()
            .flatten();
        let index_path = self.cfg.index_path();
        if index_path.is_file() {
            request.source_index = Some(index_path);
        }
        if let Ok(progress_bus) = Client::connect(&backend.bus_socket) {
            let progress_bus = std::sync::Arc::new(std::sync::Mutex::new(progress_bus));
            let reporter = self.reporter;
            request.on_progress = Some(std::sync::Arc::new(move |pct| {
                if let Ok(mut client) = progress_bus.lock() {
                    let _ = reporter.set_install_progress(&mut *client, pct);
                }
            }));
        }
        if let Some(session) = session {
            match ble::BusFeed::connect(&backend.bus_socket, self.cfg.component) {
                Ok(feed) => {
                    request.ble = Some(Box::new(feed));
                    request.ble_len = session.image_size;
                }
                // A session that cannot be reached is not a source; the plan
                // falls through to the CDN/peer, exactly as if it had closed.
                Err(e) => log::warn!(
                    "OTA {} BLE range feed unavailable: {e}",
                    self.cfg.component.wire()
                ),
            }
        }
        request.peer_url = peer_url;
        backends::serve_and_install(request, &mut |kind| dev.install(artifact, kind))
    }

    // ---------------------------------------------------------------- reboot

    /// MDB: push `scooter:power reboot` once the vehicle has been in `stand-by`
    /// for the required dwell. DBC: nothing — the DBC applies its pending image
    /// on the next natural power-on.
    pub(super) fn maybe_push_reboot(&mut self, bus: &mut dyn Bus) {
        if self.cfg.component != Component::Mdb || self.reboot_pushed {
            return;
        }
        let Some(manual) = self.reboot_manual else {
            return;
        };
        if self.vehicle_state != "stand-by" {
            return;
        }
        let required = if manual { 0 } else { STANDBY_REBOOT_MS };
        let dwell_ok = match self.standby_since {
            Some(since) => self.now.saturating_sub(since) >= required,
            None => false,
        };
        if !dwell_ok {
            return;
        }
        if let Some(reason) = self.mdb_reboot_defer_reason(bus) {
            if self.last_reboot_defer_reason != Some(reason) {
                log::info!("OTA mdb deferring activation reboot: {reason}");
                self.last_reboot_defer_reason = Some(reason);
            }
            return;
        }
        self.last_reboot_defer_reason = None;
        if effective_dry_run(&self.live, &self.cfg) {
            // Dry run: log only; the update is otherwise complete.
            let _ = self.reporter.set_idle(bus);
            self.phase = Phase::Idle;
            self.reboot_pushed = true;
            return;
        }
        if let Err(e) = bus.queue_send(Q_POWER, CMD_REBOOT.as_bytes()) {
            // A trigger that could not be delivered must not be swallowed:
            // report `reboot-failed`.
            let msg = format!(
                "Failed to trigger {} reboot: {e}",
                self.cfg.component.wire()
            );
            self.fail(bus, "reboot-failed", &msg);
            return;
        }
        self.reboot_pushed = true;
        log::info!(
            "OTA {} activation reboot queued after stand-by gate",
            self.cfg.component.wire()
        );
    }
}
