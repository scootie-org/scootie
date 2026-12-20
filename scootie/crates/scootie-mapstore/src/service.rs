//! Long-running map update service: consumes BLE map range sessions from the
//! bus, drives the range update engine, and publishes progress/result fields
//! that bluetooth relays to the phone.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::ble::{map_field, BleRangeReader, BusFeed, F_RANGE_SESSION, Q_UPDATE_MAP};
use crate::error::{MapstoreError, Result};
use crate::store::{Store, UpdateProgress, UpdateStage, UpdateStats};

pub const F_STATUS: &str = "status";
pub const F_UPDATE_VERSION: &str = "update-version";
pub const F_UPDATE_METHOD: &str = "update-method";
pub const F_DOWNLOAD_PROGRESS: &str = "download-progress";
pub const F_DOWNLOAD_BYTES: &str = "download-bytes";
pub const F_DOWNLOAD_TOTAL: &str = "download-total";
pub const F_INSTALL_PROGRESS: &str = "install-progress";
pub const F_ERROR: &str = "error";
pub const F_ERROR_MESSAGE: &str = "error-message";
pub const F_FETCHED: &str = "fetched";
pub const F_REUSED: &str = "reused";
pub const F_TOTAL: &str = "total";
pub const F_SOURCE: &str = "source";

pub const MAP_VERSION_FIELD: &str = "map-version";
pub const MAP_REGION_FIELD: &str = "map-region";
pub const MAP_ROOT_FIELD: &str = "map-root";
const PROGRESS_POLL_SLICE: Duration = Duration::from_millis(250);
const SESSION_OPEN_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceOutcome {
    Updated(UpdateStats),
    Ended,
    Ignored(String),
    Failed(String),
}

fn text(value: impl Into<String>) -> Val {
    Val::Text(value.into())
}

fn push_fields(bus: &mut Client, fields: &[(String, Val)]) -> Result<()> {
    bus.state_push(StateKey::Ota, fields)
        .map(|_| ())
        .map_err(|err| MapstoreError::new(format!("publish ota state: {err}")))
}

fn restart_map_consumers() {
    for name in ["scootie-router", "scootie-ui"] {
        let dir = PathBuf::from("/run/service").join(name);
        if !dir.is_dir() {
            continue;
        }
        for candidate in ["s6-svc", "/command/s6-svc", "/usr/bin/s6-svc"] {
            if std::process::Command::new(candidate)
                .args(["-t", dir.to_string_lossy().as_ref()])
                .status()
                .is_ok()
            {
                log::info!("mapstore restarted {name} to load the new map");
                break;
            }
        }
    }
}

fn cleared_map_fields() -> Vec<(String, Val)> {
    [
        F_STATUS,
        F_UPDATE_VERSION,
        F_UPDATE_METHOD,
        F_DOWNLOAD_PROGRESS,
        F_DOWNLOAD_BYTES,
        F_DOWNLOAD_TOTAL,
        F_INSTALL_PROGRESS,
        F_ERROR,
        F_ERROR_MESSAGE,
        F_FETCHED,
        F_REUSED,
        F_TOTAL,
        F_SOURCE,
    ]
    .into_iter()
    .map(|name| (map_field(name), text("")))
    .collect()
}

struct ProgressReporter<'a> {
    bus: &'a mut Client,
    last_phase: Option<&'static str>,
    last_pct: Option<u8>,
}

impl<'a> ProgressReporter<'a> {
    fn new(bus: &'a mut Client) -> Self {
        Self {
            bus,
            last_phase: None,
            last_pct: None,
        }
    }

    fn on_progress(&mut self, event: &UpdateProgress) {
        let phase = match event.stage {
            UpdateStage::Downloading => "downloading",
            UpdateStage::Applying => "applying",
            UpdateStage::Verifying => "verifying",
            UpdateStage::Installing => "installing",
        };
        let pct = match event.stage {
            UpdateStage::Applying => event.fetched_bytes.min(99) as u8,
            UpdateStage::Verifying => 99u8,
            UpdateStage::Installing => 100u8,
            UpdateStage::Downloading => event
                .fetched_bytes
                .min(event.total_bytes)
                .saturating_mul(99)
                .checked_div(event.total_bytes)
                .unwrap_or(0)
                .min(99) as u8,
        };
        if self.last_phase == Some(phase) && self.last_pct == Some(pct) {
            return;
        }
        self.last_phase = Some(phase);
        self.last_pct = Some(pct);
        let fields = vec![
            (map_field(F_STATUS), text(phase)),
            (map_field(F_DOWNLOAD_PROGRESS), text(pct.to_string())),
            (map_field(F_INSTALL_PROGRESS), text(pct.to_string())),
            (
                map_field(F_DOWNLOAD_BYTES),
                text(event.fetched_bytes.to_string()),
            ),
            (
                map_field(F_DOWNLOAD_TOTAL),
                text(event.total_bytes.to_string()),
            ),
        ];
        if let Err(err) = self.bus.state_push(StateKey::Ota, &fields) {
            log::warn!("mapstore progress publication failed: {err}");
        }
    }
}

/// Bus-connected map update service.
pub struct MapService {
    socket: PathBuf,
    active: PathBuf,
    bus: Client,
    frame_timeout: Duration,
    max_retries: u32,
}

impl MapService {
    pub fn connect(socket: impl Into<PathBuf>, active: impl Into<PathBuf>) -> Result<Self> {
        let socket = socket.into();
        let active = active.into();
        let bus = Client::connect(&socket).map_err(|err| {
            MapstoreError::new(format!("connect bus {}: {err}", socket.display()))
        })?;
        let mut service = Self {
            socket,
            active,
            bus,
            frame_timeout: crate::ble::DEFAULT_FRAME_TIMEOUT,
            max_retries: crate::ble::DEFAULT_MAX_RETRIES,
        };
        service.initialize_bus()?;
        Ok(service)
    }

    pub fn with_reader_timeout(mut self, timeout: Duration) -> Self {
        self.frame_timeout = timeout;
        self
    }

    pub fn with_reader_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    fn initialize_bus(&mut self) -> Result<()> {
        self.publish_active_map()?;
        let ota = self
            .bus
            .state_get(StateKey::Ota)
            .map_err(|err| MapstoreError::new(format!("read ota state: {err}")))?;
        let open = ota
            .get(&map_field(F_RANGE_SESSION))
            .map(|v| v.to_string())
            .unwrap_or_default()
            == "open";
        if !open {
            push_fields(&mut self.bus, &cleared_map_fields())?;
        }
        Ok(())
    }

    fn push_map_metadata(&mut self, version: &str, region: &str, root: &str) -> Result<()> {
        self.bus
            .state_push(
                StateKey::System,
                &[
                    (MAP_VERSION_FIELD.to_string(), text(version)),
                    (MAP_REGION_FIELD.to_string(), text(region)),
                    (MAP_ROOT_FIELD.to_string(), text(root)),
                ],
            )
            .map(|_| ())
            .map_err(|err| MapstoreError::new(format!("publish map metadata: {err}")))
    }

    fn publish_active_map(&mut self) -> Result<()> {
        let status = Store::new(&self.active).status().ok().flatten();
        let (version, region, root) = match status {
            Some(status) => (status.version, status.region, status.root),
            None => (String::new(), String::new(), String::new()),
        };
        self.push_map_metadata(&version, &region, &root)
    }

    fn publish_start(&mut self, tag: &str, total_bytes: u64) -> Result<()> {
        push_fields(
            &mut self.bus,
            &[
                (map_field(F_STATUS), text("downloading")),
                (map_field(F_UPDATE_VERSION), text(tag)),
                (map_field(F_UPDATE_METHOD), text("range")),
                (map_field(F_DOWNLOAD_PROGRESS), text("0")),
                (map_field(F_DOWNLOAD_BYTES), text("0")),
                (map_field(F_DOWNLOAD_TOTAL), text(total_bytes.to_string())),
                (map_field(F_INSTALL_PROGRESS), text("0")),
                (map_field(F_ERROR), text("")),
                (map_field(F_ERROR_MESSAGE), text("")),
                (map_field(F_FETCHED), text("0")),
                (map_field(F_REUSED), text("0")),
                (map_field(F_TOTAL), text(total_bytes.to_string())),
                (map_field(F_SOURCE), text("ble")),
            ],
        )
    }

    fn publish_stats(&mut self, fetched: u64, reused: u64, total: u64) -> Result<()> {
        push_fields(
            &mut self.bus,
            &[
                (map_field(F_FETCHED), text(fetched.to_string())),
                (map_field(F_REUSED), text(reused.to_string())),
                (map_field(F_TOTAL), text(total.to_string())),
                (map_field(F_SOURCE), text("ble")),
            ],
        )
    }

    fn publish_terminal_success(
        &mut self,
        tag: &str,
        stats: &UpdateStats,
        total: u64,
        up_to_date: bool,
    ) -> Result<()> {
        self.publish_stats(stats.fetched_bytes, stats.reused_bytes, total)?;
        let version = if stats.target_version.is_empty() {
            tag
        } else {
            stats.target_version.as_str()
        };
        let status = Store::new(&self.active).status().ok().flatten();
        if let Some(status) = status {
            self.push_map_metadata(&status.version, &status.region, &status.root)?;
        } else if !version.is_empty() {
            self.push_map_metadata(version, "", &stats.target_root)?;
        }
        let status = if up_to_date { "up_to_date" } else { "success" };
        let fetched_text = stats.fetched_bytes.to_string();
        let total_text = total.to_string();
        push_fields(
            &mut self.bus,
            &[
                (map_field(F_STATUS), text(status)),
                (map_field(F_UPDATE_VERSION), text(version)),
                (map_field(F_UPDATE_METHOD), text("range")),
                (map_field(F_DOWNLOAD_PROGRESS), text("100")),
                (map_field(F_DOWNLOAD_BYTES), text(fetched_text.clone())),
                (map_field(F_DOWNLOAD_TOTAL), text(total_text)),
                (map_field(F_INSTALL_PROGRESS), text("100")),
                (map_field(F_ERROR), text("")),
                (map_field(F_ERROR_MESSAGE), text("")),
            ],
        )?;
        Ok(())
    }

    fn publish_terminal_error(&mut self, detail: &str, fetched: u64, total: u64) -> Result<()> {
        let _ = self.publish_stats(fetched, 0, total);
        push_fields(
            &mut self.bus,
            &[
                (map_field(F_STATUS), text("error")),
                (map_field(F_ERROR), text("map-update-failed")),
                (map_field(F_ERROR_MESSAGE), text(detail)),
                (map_field(F_DOWNLOAD_PROGRESS), text("")),
                (map_field(F_INSTALL_PROGRESS), text("")),
                (map_field(F_DOWNLOAD_BYTES), text(fetched.to_string())),
                (map_field(F_DOWNLOAD_TOTAL), text(total.to_string())),
            ],
        )
    }

    fn connect_session_feed(&self, expected_tag: &str) -> std::result::Result<BusFeed, String> {
        let start = Instant::now();
        loop {
            let error = match BusFeed::connect(&self.socket) {
                Ok(feed) if feed.session().tag == expected_tag => return Ok(feed),
                Ok(feed) => format!(
                    "map range tag mismatch: session has {:?}, open requested {:?}",
                    feed.session().tag,
                    expected_tag
                ),
                Err(err) => err.to_string(),
            };
            if start.elapsed() >= SESSION_OPEN_WAIT {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Handle a `range-session:open:<tag>` request to completion.
    pub fn handle_open(&mut self, tag: &str) -> Result<UpdateStats> {
        if tag.is_empty() {
            let message = "empty map range session tag".to_string();
            let _ = self.publish_terminal_error(&message, 0, 0);
            return Err(MapstoreError::new(message));
        }
        log::info!("mapstore BLE map update session started for tag {tag:?}");
        let feed = match self.connect_session_feed(tag) {
            Ok(feed) => feed,
            Err(err) => {
                let _ = self.publish_terminal_error(&err, 0, 0);
                return Err(MapstoreError::new(err));
            }
        };
        let session = feed.session().clone();
        if let Err(err) = self.publish_start(tag, session.image_size) {
            log::warn!("mapstore start status publication failed: {err}");
        }
        let reader = BleRangeReader::new(Box::new(feed), session.clone())
            .with_frame_timeout(self.frame_timeout)
            .with_max_retries(self.max_retries);
        let store = Store::new(&self.active);
        let expected_sha = Some(session.sha256());
        let mut last_fetched = 0u64;
        let result = {
            let mut reporter = ProgressReporter::new(&mut self.bus);
            store.update_from_reader_with_progress_and_sha(&reader, expected_sha, &mut |event| {
                if event.fetched_bytes > last_fetched {
                    last_fetched = event.fetched_bytes;
                }
                reporter.on_progress(event);
            })
        };
        match result {
            Ok(stats) => {
                if let Err(err) =
                    self.publish_terminal_success(tag, &stats, session.image_size, stats.up_to_date)
                {
                    log::warn!("mapstore terminal status publication failed: {err}");
                }
                log::info!(
                    "mapstore BLE map update {} tag={} root={} fetched={} reused={}",
                    if stats.up_to_date {
                        "up-to-date"
                    } else {
                        "complete"
                    },
                    tag,
                    stats.target_root,
                    stats.fetched_bytes,
                    stats.reused_bytes
                );
                if !stats.up_to_date {
                    restart_map_consumers();
                }
                Ok(stats)
            }
            Err(err) => {
                let detail = err.to_string();
                let _ = self.publish_terminal_error(&detail, last_fetched, session.image_size);
                log::error!("mapstore BLE map update failed for tag {tag:?}: {detail}");
                Err(err)
            }
        }
    }

    /// Wait for one queue item and process it. `None` means the wait elapsed.
    pub fn process_next(&mut self, wait: Duration) -> Result<Option<ServiceOutcome>> {
        let deadline_ms = (wait.as_millis().clamp(1, u64::MAX as u128)) as u64;
        let payload = match self.bus.queue_receive(Q_UPDATE_MAP, deadline_ms) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(err) if err.is_timeout() || err.is_idle() => return Ok(None),
            Err(err) => return Err(MapstoreError::new(format!("receive {Q_UPDATE_MAP}: {err}"))),
        };
        let text = String::from_utf8(payload)
            .map_err(|_| MapstoreError::new(format!("non-UTF-8 request on {Q_UPDATE_MAP}")))?;
        let request = text.trim();
        if let Some(tag) = request.strip_prefix("range-session:open:") {
            match self.handle_open(tag) {
                Ok(stats) => Ok(Some(ServiceOutcome::Updated(stats))),
                Err(err) => Ok(Some(ServiceOutcome::Failed(err.to_string()))),
            }
        } else if request == "range-session:end" {
            log::info!("mapstore BLE map range session ended");
            Ok(Some(ServiceOutcome::Ended))
        } else {
            log::warn!("mapstore ignoring unknown {Q_UPDATE_MAP} request {request:?}");
            Ok(Some(ServiceOutcome::Ignored(request.to_string())))
        }
    }

    /// Long-running service loop used by the `service` CLI.
    pub fn run_forever(&mut self) -> Result<()> {
        loop {
            match self.process_next(Duration::from_millis(1000)) {
                Ok(_) => {}
                Err(err) => {
                    log::error!("mapstore service bus error: {err}");
                    std::thread::sleep(PROGRESS_POLL_SLICE);
                }
            }
        }
    }
}
