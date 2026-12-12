//! Resumable artifact downloads and explicit `update-from-file:` /
//! `update-from-url:` entry points.

use crate::bus::Bus;

use super::helpers::{
    artifact_path, filename, local_source_path, parse_update_source, sibling_zck,
};
use super::{Phase, Service, DOWNLOAD_CHUNK};
use crate::config::{Component, Method};
use crate::device::UpdateTransport;
use crate::range::backends::cdn::zck_url;
use crate::swupdate::SourceKind;
use crate::version::version_from_asset_name;

impl Service {
    /// A download or install failure: release both phase holds and publish the
    /// code. There is no intermediate artefact to fall back from — the plan is
    /// the release's own delta SWU.
    fn download_failure(&mut self, bus: &mut dyn Bus, code: &str, message: &str) {
        self.release_hold(bus, "install");
        self.release_hold(bus, "download");
        self.fail(bus, code, message);
    }

    pub(super) fn start_download(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        url: &str,
        dest: &str,
    ) {
        self.dl_url = url.to_string();
        self.dl_dest = dest.to_string();
        self.dl_done = 0;
        match dev.download_open(url, dest, 0) {
            Ok(total) => {
                self.dl_total = total;
                self.phase = Phase::Downloading;
                let _ = self.reporter.set_download_progress(bus, 0, total);
            }
            Err(e) => {
                self.download_failure(bus, e.download_code(), &format!("download open: {e}"));
            }
        }
    }

    pub(super) fn download_step(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        match dev.download_step(&self.dl_url, DOWNLOAD_CHUNK) {
            Ok((done, complete)) => {
                self.dl_done = done;
                let _ = self
                    .reporter
                    .set_download_progress(bus, done, self.dl_total);
                if complete {
                    let artifact = self.dl_dest.clone();
                    // Verify the expected digest (from the channel manifest's
                    // `sha256` or an explicit `#sha256=` on a URL source) after
                    // the transfer, before `swupdate` is ever invoked.
                    if let Some(expected) = self.pending_checksum.take() {
                        if let Err(e) = dev.verify_sha256(&artifact, &expected) {
                            self.download_failure(
                                bus,
                                "checksum-mismatch",
                                &format!("Checksum verification failed: {e}"),
                            );
                            return;
                        }
                    }
                    self.release_hold(bus, "download");
                    let target = self.target.clone();
                    let manual = self.dl_manual;
                    // A downloaded `update-from-url` / `ota install http(s)://*.swu`
                    // may be a delta `.swu` (declaring `type = "delta"` in its
                    // `sw-description`). Upgrade to `Method::Delta` so the
                    // loopback range server serves its sibling `.img.zck`.
                    if self.method == Method::Full
                        && crate::sourceindex::is_delta_swu(std::path::Path::new(&artifact))
                    {
                        self.method = Method::Delta;
                        if self.zck_url.is_empty() && !self.dl_url.ends_with(".full.swu") {
                            self.zck_url = zck_url(&self.dl_url).unwrap_or_default();
                        }
                        let tag = target.as_deref().unwrap_or("");
                        self.source = if self.ble_session(bus, tag).is_some() {
                            SourceKind::Ble
                        } else if !self.zck_url.is_empty() {
                            SourceKind::Cdn
                        } else if self.cfg.component == Component::Dbc {
                            SourceKind::Peer
                        } else {
                            SourceKind::Cdn
                        };
                        let _ = self
                            .reporter
                            .set_downloading(bus, tag, Method::Delta.wire());
                    }
                    self.install_artifact(bus, dev, &artifact, target, manual);
                }
            }
            Err(e) => {
                self.download_failure(bus, e.download_code(), &format!("download: {e}"));
            }
        }
    }

    /// `update-from-file:` / `update-from-url:`, with an optional
    /// `#sha256=`/`:sha256:` suffix.
    pub(super) fn update_from_source(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        source: &str,
        is_file: bool,
    ) {
        self.refresh_installed(bus, dev);
        if self.phase != Phase::Idle || self.gate_window_open() {
            return;
        }
        self.update_from_source_owned(bus, dev, source, is_file);
    }

    fn update_from_source_owned(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn UpdateTransport,
        source: &str,
        is_file: bool,
    ) {
        let (src, checksum) = parse_update_source(source);
        // `file://` resolves to a local path, accepted by both `ota install`
        // and `update-from-file:`.
        let src = if is_file {
            local_source_path(&src)
        } else {
            src
        };
        if !src.ends_with(".swu") {
            self.fail(bus, "invalid-file", "File is not a .swu image");
            return;
        }
        let version = version_from_asset_name(&src);
        self.target = Some(version.clone());
        self.method = Method::Full;
        self.dl_manual = true;
        self.local_zck = None;
        self.zck_url = if !is_file && !src.ends_with(".full.swu") {
            zck_url(&src).unwrap_or_default()
        } else {
            String::new()
        };
        let _ = self
            .reporter
            .set_downloading(bus, &version, Method::Full.wire());

        if !is_file {
            // An HTTP/HTTPS source downloads first; the download tail then
            // inspects the `.swu` (delta vs full) and installs.
            self.hold(bus, "download");
            self.pending_checksum = checksum;
            let dest = artifact_path(&self.cfg.dir(), filename(&src), &version);
            self.start_download(bus, dev, &src, &dest);
            return;
        }

        // A local file: no download, straight to the checksum-verified install.
        // The install hold covers the checksum verification.
        self.hold(bus, "install");
        match dev.local_file_size(&src) {
            Ok(Some(_)) => {
                if let Some(expected) = checksum.as_deref() {
                    if let Err(e) = dev.verify_sha256(&src, expected) {
                        self.release_hold(bus, "install");
                        self.fail(
                            bus,
                            "checksum-mismatch",
                            &format!("Checksum verification failed: {e}"),
                        );
                        return;
                    }
                }
                // Detect delta `.swu`s (e.g. BLE handoff or local delta beside
                // `.img.zck`) so `serve_delta()` starts the loopback range
                // server before invoking `swupdate`.
                if let Some(zck) = sibling_zck(&src) {
                    self.method = Method::Delta;
                    self.source = SourceKind::LocalFile;
                    self.local_zck = Some(std::path::PathBuf::from(zck));
                    let _ = self
                        .reporter
                        .set_downloading(bus, &version, Method::Delta.wire());
                } else if crate::sourceindex::is_delta_swu(std::path::Path::new(&src)) {
                    self.method = Method::Delta;
                    self.source = self.delta_source_for_local_swu(bus, &version);
                    let _ = self
                        .reporter
                        .set_downloading(bus, &version, Method::Delta.wire());
                } else {
                    self.source = SourceKind::LocalFile;
                }
                self.install_artifact(bus, dev, &src, Some(version), true);
                self.local_zck = None;
            }
            Ok(None) => {
                self.release_hold(bus, "install");
                self.fail(bus, "file-not-found", &format!("File not found: {src}"));
            }
            Err(e) => {
                self.release_hold(bus, "install");
                self.fail(
                    bus,
                    "file-not-found",
                    &format!("File not found: {src}: {e}"),
                );
            }
        }
    }
}
