//! The update service: channel checks, downloads, installs, reboots, the boot
//! guard, and the commit gate.
//!
//! Runs as one explicit, deterministic state machine driven by a virtual clock:
//! [`Service::pump`] drains the command queues and diffs watched bus state, and
//! [`Service::advance_to`] executes timers and work that have become due.

use scootie_bus::state_keys_capnp::StateKey;
use std::collections::BTreeMap;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;

use crate::boot;
use crate::bus::*;
use crate::config::{
    effective_channel, effective_check_interval, effective_download_budget, effective_dry_run,
    effective_releases_url, infer_channel_from_version, Channel, Component, LiveSettings, Method,
    ServiceConfig,
};
use crate::device::UpdateTransport;
use crate::device::{Release, UpdateObservation, UpdatePhase, UpdateState};
use crate::range::backends::{self, ble, cdn::zck_url, peer, Availability, DeltaInstall, Trigger};
use crate::status::{Reporter, TransferStats, PREVIEW_ERROR, PREVIEW_READY, PREVIEW_UNAVAILABLE};
use crate::swupdate::SourceKind;
use crate::version::{cmp_version, version_from_asset_name};

/// How the loopback range server is hosted around a delta install.
///
/// `None` on [`Service::new`] keeps the scripted-transport tests exactly as the install record
/// left them (the transport installs directly); the shipped binary opts in with
/// [`Service::with_range_backend`].
#[derive(Clone, Debug)]
pub struct RangeBackend {
    /// The range-cache root: `/data/ota` on target.
    pub cache_root: std::path::PathBuf,
    /// The broker socket the BLE feed opens its own connection to.
    pub bus_socket: std::path::PathBuf,
    /// Whether this board may pull the peer's loopback server.
    pub peer: bool,
    /// The loopback bind (`127.0.0.1:9180` on target).
    pub bind: std::net::SocketAddr,
    /// The MDB's link-facing bind, used only while an MDB-driven DBC update is
    /// active; `None` on the DBC.
    pub link_bind: Option<std::net::SocketAddr>,
}

impl RangeBackend {
    /// The on-target backend: `/data/ota` cache, the service's broker socket,
    /// the fixed loopback port, and the peer gate left to the service's own
    /// board/active-update facts.
    pub fn on_target(bus_socket: impl Into<std::path::PathBuf>) -> RangeBackend {
        RangeBackend {
            cache_root: std::path::PathBuf::from("/data/ota"),
            bus_socket: bus_socket.into(),
            peer: true,
            bind: crate::range::default_bind(),
            // The MDB's own link address; the listener is only created while a
            // DBC update is active and accepts only the DBC.
            link_bind: Some(std::net::SocketAddr::from((
                [192, 168, 7, 1],
                crate::range::PORT,
            ))),
        }
    }
}

/// One download step's byte budget (`download_step`).
pub const DOWNLOAD_CHUNK: u64 = 1 << 20;
/// A queue read that does not wait (`queue_receive` with a 1 ms slice).
const NONBLOCKING_MS: u64 = 1;
/// The MDB waits for the vehicle to have been in `stand-by` this long before a
/// non-manual reboot.
pub const STANDBY_REBOOT_MS: u64 = 180_000;
/// Maximum asynchronous wait for the processed power block (and, on the DBC,
/// the lifecycle acknowledgement) before a boot-region write.
///
/// This is not a short retry budget: the supervisor starts this service and pm
/// independently, and on a cold boot pm can be several seconds behind. Ten
/// seconds measured from service start made a *healthy* device fail the write
/// with a timeout while pm was still coming up (observed on the MDB, published
/// as `install-failed`). The wait is bounded, but it is bounded by how long a
/// real boot needs, not by how fast the bus replies once pm is there.
pub const BOOT_GUARD_TIMEOUT_MS: u64 = 60_000;

/// The phase the service is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Downloading,
    /// Waiting for processed power/DBC protection before the boot-region write
    /// on a later advance.
    BootInstalling,
    PendingReboot,
}

pub struct Service {
    pub cfg: ServiceConfig,
    pub live: LiveSettings,
    pub reporter: Reporter,
    pub phase: Phase,
    now: u64,
    installed: String,
    variant: String,
    method: Method,
    target: Option<String>,
    /// The checksum a pending `update-from-url` download must match.
    pending_checksum: Option<String>,
    // download in flight
    dl_url: String,
    dl_dest: String,
    dl_total: u64,
    dl_done: u64,
    /// Whether the source was a manual request (a file/URL push reboots as soon
    /// as the vehicle is in `stand-by`; a channel update waits out the dwell).
    dl_manual: bool,
    /// The source the current install's bytes come from (published in status).
    source: SourceKind,
    /// Inhibitor set members the service currently holds, by phase.
    held: BTreeMap<String, String>,
    // observed vehicle/settings state
    vehicle_state: String,
    standby_since: Option<u64>,
    dbc_updating: bool,
    reboot_manual: Option<bool>,
    pub(crate) reboot_pushed: bool,
    /// Boot maintenance is pending; arm when the vehicle is stationary.
    boot_pending: bool,
    check_due_ms: u64,
    error: Option<(String, String)>,
    /// The commit gate's marker/quarantine store. The harness points it
    /// at its scratch dir; on target it is `/data/ota/commit-gate-<c>.json`.
    pub gate_store: crate::commitgate::Store,
    /// The open gate window, if any. Held here so `advance_work` cannot forget
    /// one and so a tick never re-reads persistent storage.
    pub(crate) gate: Option<crate::gate::Window>,
    /// U-Boot's boot-counter reset (`fw_setenv bootcount 0`) while a window
    /// is open or resumed. Injected so tests can observe the call.
    pub boot_count_hold: crate::gate::BootCountHold,
    /// The DBC activation-attempt record. [`crate::dbcstate`] owns the file,
    /// its schema and its atomic write; this is only the path the service
    /// clears through (the operation store's record, the install record's caller). Public so tests and the
    /// harness can point it at scratch space instead of `/data/ota`.
    pub activation_attempt_path: std::path::PathBuf,
    /// The boot-region attempt marker. It ties a write to a boot ID, the
    /// rootfs artifact current when it was armed, and the verified asset
    /// identity, so the retry guard and a commit-gate rollback can discard the
    /// write from the same attempt. Appended last so the BLE/gate regions are
    /// untouched.
    pub boot_store: crate::boot::Store,
    /// The verified asset identity this attempt is writing.
    boot_asset: Option<String>,
    boot_guard_deadline: u64,
    boot_dbc_started: bool,
    /// Whether an update operation currently owns the service. Commands drained
    /// while it is set are consumed and ignored; success, failure, and
    /// cancellation clear it.
    busy: bool,
    /// Set when the DBC's `dbc:command poweroff` was consumed (the vehicle's
    /// clean-halt request; the harness asserts the consumer exists).
    dbc_poweroff_seen: bool,
    /// A DBC activation reboot was already retried in this boot. A second
    /// same-boot observation must report the pending reboot, not loop.
    dbc_activation_retried: bool,
    /// The loopback range server around a delta install. `None` = the
    /// transport installs directly (the scripted tests, a local-file install).
    pub range: Option<RangeBackend>,
    /// The published `.zck` url the delta plan serves (derived from the SWU
    /// asset url).
    zck_url: String,
    /// Set when the loopback port could not be taken at startup: delta installs
    /// then fail closed instead of running without a range server.
    range_blocked: bool,
    /// The local `.zck` this operation serves in place. Its plan is read by
    /// the range backend, just like a remote source's.
    local_zck: Option<std::path::PathBuf>,
    /// Set while an install owns the slots: the idle indexer stands down.
    install_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Prevents overlapping background `zck` scans from racing on `source.zck.tmp`.
    indexing_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The zchunk header of the slot the last delta install wrote. Persisted as
    /// `source.zhr.pending` across reboot and promoted on verified commit.
    pending_index: Option<Vec<u8>>,
    /// MDB-only link-facing range server (`192.168.7.1:9180`, allowing only
    /// `192.168.7.2`) hosting a staged DBC `.img.zck` while `vehicle.dbc-updating`
    /// is active. Torn down as soon as `dbc-updating` clears or on stop.
    dbc_peer_server: Option<crate::range::RangeServer>,
    /// Committed artifact whose post-commit bus closeout (`finish_verified_update`)
    /// failed on a transient bus error (e.g. DBC starting before the USB bridge
    /// connects to the MDB). Retried automatically in `advance_work()`.
    pending_finish: Option<String>,
    /// Deferred commit-gate verdict to publish once `pending_finish` succeeds.
    pending_gate_verdict: Option<String>,
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let reporter = Reporter::new(cfg.component);
        let activation_attempt_path = crate::dbcstate::default_path(cfg.component.wire());
        let gate_store = crate::commitgate::Store::new(cfg.component.wire());
        let boot_store = crate::boot::Store::new(cfg.component.wire());
        Service {
            cfg,
            install_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            indexing_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending_index: None,
            live: LiveSettings::default(),
            reporter,
            phase: Phase::Idle,
            now: 0,
            installed: String::new(),
            variant: String::new(),
            method: Method::Delta,
            target: None,
            pending_checksum: None,
            dl_url: String::new(),
            dl_dest: String::new(),
            dl_total: 0,
            dl_done: 0,
            dl_manual: false,
            source: SourceKind::Cdn,
            held: BTreeMap::new(),
            vehicle_state: String::new(),
            standby_since: None,
            dbc_updating: false,
            reboot_manual: None,
            reboot_pushed: false,
            boot_pending: false,
            check_due_ms: 0,
            error: None,
            gate_store,
            gate: None,
            boot_count_hold: Box::new(crate::gate::fw_setenv_bootcount),
            activation_attempt_path,
            boot_store,
            boot_asset: None,
            boot_guard_deadline: 0,
            boot_dbc_started: false,
            busy: false,
            dbc_poweroff_seen: false,
            dbc_activation_retried: false,
            range: None,
            zck_url: String::new(),
            range_blocked: false,
            local_zck: None,
            dbc_peer_server: None,
            pending_finish: None,
            pending_gate_verdict: None,
        }
    }

    pub(crate) fn has_pending_finish(&self) -> bool {
        self.pending_finish.is_some()
    }

    pub(crate) fn set_pending_gate_verdict(&mut self, verdict: &str) {
        self.pending_gate_verdict = Some(verdict.to_string());
    }

    /// Host the loopback range server around delta installs, fed by the
    /// byte-source precedence. The shipped binary opts in; every scripted transport
    /// keeps [`Service::new`]'s direct install.
    pub fn with_range_backend(mut self, backend: RangeBackend) -> Service {
        self.range = Some(backend);
        self
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    /// Claim the single update-operation slot. Returns false when an operation
    /// already owns the service.
    fn begin_operation(&mut self) -> bool {
        if self.busy || self.dbc_poweroff_seen {
            return false;
        }
        self.busy = true;
        true
    }

    // ------------------------------------------------------------- lifecycle

    /// Bring the service up: read the installed version and the settings, seed
    /// the `ota` status, recover the durable install record, and arm the first
    /// automatic check.
    pub fn start(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        log::info!("OTA {} starting; reconciling durable update state", self.cfg.component.wire());
        // Clear any crash-orphaned suspend/power inhibitors owned by this
        // component so a previous crash mid-download/install/boot-write cannot
        // permanently block suspend/hibernate.
        for phase in ["download", "preparing", "install", "boot", "commit-gate"] {
            let member = inhibit_member(self.cfg.component, phase);
            let _ = bus.set_remove(SET_POWER_INHIBITS, &member);
        }
        self.refresh_settings(bus);
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));
        // Probe the loopback range server address at startup: if the
        // port is already taken, a delta install would have no byte source —
        // fail closed (and say so) rather than install without one.
        self.range_blocked = false;
        if let Some(range) = &self.range {
            match std::net::TcpListener::bind(range.bind) {
                Ok(listener) => drop(listener),
                Err(e) => {
                    log::error!(
                        "OTA {}: range server bind {} unavailable: {e}; delta installs are refused",
                        self.cfg.component.wire(),
                        range.bind
                    );
                    self.range_blocked = true;
                }
            }
        }
        self.refresh_installed(bus, dev);
        self.refresh_vehicle(bus);
        self.sync_dbc_peer_server();
        // Seed the reported method with the delta default; the first real plan
        // overwrites `update-method` when it starts downloading.
        self.method = Method::Delta;
        // The seed status must describe the durable record, not a wish: an
        // install that is still waiting for its verdict is `pending-reboot`
        // across the reboot. Publishing `idle` here made the commit gate's own
        // probe (`status == pending-reboot`) fail on every boot after an
        // install, so every window ended in a rollback of a perfectly good
        // image - the device reverted to the flashed release ~20 min after the
        // update, with no error anywhere.
        let pending = match dev.update_state() {
            Ok(state) if state.needs_commit() => Some(state.observation.pending_version.clone()),
            _ => None,
        };
        let _ = self.reporter.initialize(bus, Method::Delta.wire());
        if let Some(version) = pending {
            let target = (!version.is_empty()).then_some(version.as_str());
            let _ = self.reporter.set_pending_reboot(bus, target);
        }
        self.check_due_ms = self
            .now
            .saturating_add(effective_check_interval(&self.live, &self.cfg));
        // Startup reconciliation is itself one update operation: nothing may
        // overlap a commit, rollback or gate decision made here.
        self.busy = true;
        self.reconcile_pending_update(bus, dev);
        // Startup installs nothing from the cache: an install begins from an
        // explicit source (local file, URL, BLE drop or `apply-staged-updates`).
        // Skip re-hashing a 256 MiB slot while a commit gate is open and a
        // persisted `source.zhr.pending` is already waiting to be promoted.
        if !(self.gate_window_open()
            && crate::sourceindex::pending_path(&self.cfg.index_path()).is_file())
        {
            self.index_running_slot();
        }
        self.busy = self.phase == Phase::Downloading;
        self.boot_pending = self.cfg.boot_update;
    }

    /// Drain this instance's command queue and diff watched bus state.
    ///
    /// Only `scooter:update:<component>` is consumed here. `start-dbc` /
    /// `complete-dbc` are pushed on `scooter:update` for the MDB vehicle
    /// service, the sole consumer; the update service itself never receives
    /// from that queue.
    pub fn pump(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        self.refresh_settings(bus);
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));
        self.refresh_vehicle(bus);
        self.sync_dbc_peer_server();
        let queue = update_queue(self.cfg.component);
        loop {
            match bus.queue_receive(&queue, NONBLOCKING_MS) {
                Ok(Some(payload)) => {
                    let cmd = String::from_utf8_lossy(&payload).into_owned();
                    self.handle_command(bus, dev, &cmd);
                }
                _ => break,
            }
        }
        // The DBC's clean-halt request (`dbc:command`). vehicle-service
        // publishes it before cutting the dashboard rail; this service is the
        // DBC-side consumer. The DBC's OS root is a read-only squashfs, so the
        // durable action is flushing stores and refusing new work.
        if self.cfg.component == Component::Dbc {
            loop {
                match bus.queue_receive(Q_DBC_COMMAND, NONBLOCKING_MS) {
                    Ok(Some(payload)) => {
                        let cmd = String::from_utf8_lossy(&payload).into_owned();
                        self.on_dbc_command(bus, &cmd);
                    }
                    _ => break,
                }
            }
        }
    }

    /// Handle one `dbc:command`. Only `poweroff` is produced today; an unknown
    /// payload is ignored rather than guessed at.
    fn on_dbc_command(&mut self, bus: &mut Client, cmd: &str) {
        if cmd.trim() != CMD_DBC_POWEROFF {
            return;
        }
        self.dbc_poweroff_seen = true;
        // Nothing new may start in the seconds before the rail goes away.
        self.check_due_ms = u64::MAX;
        self.busy = true;
        if self.phase == Phase::Idle {
            let _ = self.reporter.set_heartbeat(bus, self.now);
        }
        match std::process::Command::new("sync").status() {
            Ok(status) if status.success() => eprintln!(
                "scootie-update: dbc:command poweroff — store synced before the rail cut"
            ),
            _ => eprintln!(
                "scootie-update: dbc:command poweroff — `sync` failed; the rail cut follows anyway"
            ),
        }
    }

    /// Whether the DBC clean-halt request was consumed (harness observable).
    pub fn dbc_poweroff_seen(&self) -> bool {
        self.dbc_poweroff_seen
    }

    /// The armed automatic-check deadline (`u64::MAX` after a stop; tests and
    /// diagnostics read it).
    pub fn check_due_ms(&self) -> u64 {
        self.check_due_ms
    }

    /// Whether an install currently holds the `install_active` flag (tests).
    pub fn is_install_active(&self) -> bool {
        self.install_active
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Graceful stop (SIGTERM/SIGINT): disarm the automatic check and the gate
    /// tick, flush the live OTA status, persist the open commit-gate marker, and
    /// leave every staging/download/gate file untouched.
    ///
    /// Do **not** clean the staging dir or abort a download: the next start's
    /// `reconcile_pending_update` resumes from the install record, and its
    /// cache housekeeping reclaims the staged artifacts. Nothing staged is
    /// installed at startup.
    ///
    /// Every inhibitor member this process took is released here. The member is
    /// the only record of the hold (there is no connection to die), so a
    /// graceful stop must remove it; a crash leaves it for vehicle-service's
    /// watchdog (`install:dbc`) so the rail is never cut mid-write.
    pub fn stop(&mut self, bus: &mut Client, _dev: &mut dyn UpdateTransport) {
        log::info!("OTA {} stopping phase={:?}", self.cfg.component.wire(), self.phase);
        // No timer may survive the process: the check is the only deadline the
        // service schedules, and the gate tick runs from `advance_work`.
        self.check_due_ms = u64::MAX;
        self.stop_dbc_peer_server();
        self.complete_boot_dbc(bus);
        for (_, member) in std::mem::take(&mut self.held) {
            let _ = bus.set_remove(SET_POWER_INHIBITS, &member);
        }
        // Flush what the current phase last knew, without changing it: a
        // downloading service publishes its byte progress, everything else its
        // heartbeat, so a dashboard/cloud observer sees the last real state.
        match self.phase {
            Phase::Downloading => {
                let _ = self
                    .reporter
                    .set_download_progress(bus, self.dl_done, self.dl_total);
            }
            _ => {
                let _ = self.reporter.set_heartbeat(bus, self.now);
            }
        }
        if let Some(window) = self.gate.as_ref() {
            // Already saved on every gate step; this is the final flush if a
            // marker field changed since the last save.
            let _ = self.gate_store.save(&window.marker);
        }
    }

    /// Advance to `now_ms` and run whatever that time has made due.
    pub fn advance_to(&mut self, now_ms: u64, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        self.now = now_ms;
        self.pump(bus, dev);
        self.advance_work(bus, dev);
    }

    /// The work the state machine performs for the current instant.
    pub fn advance_work(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        if let Some(artifact) = self.pending_finish.clone() {
            if self.finish_verified_update(bus, &artifact).is_ok() {
                self.pending_finish = None;
                self.error = None;
                if let Some(verdict) = self.pending_gate_verdict.take() {
                    let _ = self.gate_store.clear();
                    self.publish_gate(bus, &verdict, "");
                }
            } else {
                return;
            }
        }
        if self.boot_dbc_started && self.phase != Phase::BootInstalling {
            self.complete_boot_dbc(bus);
            if self.boot_dbc_started {
                return;
            }
            self.busy = self.phase != Phase::Idle;
        }
        match self.phase {
            Phase::Downloading => self.download_step(bus, dev),
            Phase::BootInstalling => self.boot_write_step(bus, dev),
            Phase::PendingReboot => self.maybe_push_reboot(bus),
            Phase::Idle => {}
        }
        // Defer maintenance until vehicle readiness is known and stationary.
        // Once armed, asynchronous guards run on later ticks; no boot write
        // runs while the gate is evaluating a rootfs (the boot-region coupling).
        if self.boot_pending && self.phase == Phase::Idle && !self.busy
            && !self.gate_window_open() && !self.dbc_poweroff_seen
            && matches!(self.vehicle_state.as_str(), "parked" | "stand-by")
            && !(self.cfg.component == Component::Dbc && self.dbc_updating)
        {
            self.boot_pending = false;
            let _ = self.maybe_boot_update(bus, dev);
        }
        // The commit gate's 15 s tick, independent of the phase machine.
        self.advance_commit_gate(bus, dev);
        // The automatic check; manual commands are not gated on this.
        let interval = effective_check_interval(&self.live, &self.cfg);
        if interval > 0 && self.phase == Phase::Idle && self.now >= self.check_due_ms {
            self.check_due_ms = self.now.saturating_add(interval);
            self.check_for_updates(bus, dev);
        }
    }

    // --------------------------------------------------------------- commands

    fn handle_command(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport, cmd: &str) {
        // One update operation owns the service at a time. A command that
        // arrives mid-operation is consumed and ignored — never queued, never
        // applied on top of the running one.
        if !self.begin_operation() {
            log::warn!("OTA {} command rejected: operation already in progress", self.cfg.component.wire());
            return;
        }
        let cmd = cmd.trim();
        let kind = match cmd.split(':').next().unwrap_or("") {
            "check-now" => "check-now", "preview-channel" => "preview-channel",
            "update-from-file" => "update-from-file", "update-from-url" => "update-from-url",
            "ota-install" => "ota-install",
            "apply-staged-updates" => "apply-staged-updates", _ => "unknown",
        };
        if kind == "unknown" { log::warn!("OTA {} unknown command ignored", self.cfg.component.wire()); }
        else { log::info!("OTA {} command={kind}", self.cfg.component.wire()); }
        if cmd == "check-now" {
            self.check_for_updates(bus, dev);
        } else if let Some(channel) = cmd.strip_prefix("preview-channel:") {
            self.preview_channel(bus, dev, channel.trim());
        } else if let Some(source) = cmd.strip_prefix("update-from-file:") {
            self.update_from_source(bus, dev, source.trim(), true);
        } else if let Some(source) = cmd.strip_prefix("update-from-url:") {
            self.update_from_source(bus, dev, source.trim(), false);
        } else if let Some(payload) = cmd.strip_prefix("ota-install:") {
            // `ota install <source>` — a local path, a `file://` URL, or an
            // `http(s)://` URL. The optional `--swu` path rides on the second
            // line.
            self.ota_install(bus, dev, payload);
        } else if cmd == "apply-staged-updates" {
            // A `.swu` staged in this component's dir by the installer or over
            // SSH is announced with this path-free command. The service owns
            // discovery; no `check-now` is involved.
            self.apply_staged_updates(bus, dev);
        }
        // Any other command is logged and ignored.
        // A download continues asynchronously and keeps the operation; every
        // other outcome has released it by now.
        if self.phase != Phase::Downloading {
            self.busy = false;
        }
    }

    // ------------------------------------------------------------ observation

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

    fn refresh_settings(&mut self, bus: &mut Client) {
        let rebased = bus
            .state_get(StateKey::Settings)
            .ok()
            .map(|h| LiveSettings::from_fields(self.cfg.component, &h));
        if let Some(live) = rebased {
            self.live = live;
        }
    }

    /// Refresh the installed fact from the bus, then let the running rootfs
    /// correct a stale published value. The transport reads the running
    /// `VERSION_ID` from the booted slot's `/etc/os-release`; an absent value is
    /// an absent fact, never a default. A transport error here is
    /// not fatal to a version refresh — the published value stays.
    fn refresh_installed(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        let key = match self.cfg.component {
            Component::Mdb => StateKey::VersionMdb,
            Component::Dbc => StateKey::VersionDbc,
        };
        let (version, variant) = match bus.state_get(key) {
            Ok(h) => (
                match h.get("version_id") {
                    Some(Val::Text(v)) => Some(v.clone()),
                    _ => None,
                },
                match h.get("variant_id") {
                    Some(Val::Text(v)) => Some(v.clone()),
                    _ => None,
                },
            ),
            Err(_) => (None, None),
        };
        let mut installed = crate::version::Installed::from_bus(
            version.as_deref(),
            variant.as_deref(),
        );
        let running = dev.running_version().ok();
        installed.prefer_running(running.as_deref());
        if !installed.version.is_empty() {
            self.installed = installed.version;
        }
        if !installed.variant.is_empty() {
            self.variant = installed.variant;
        }
    }

    fn refresh_vehicle(&mut self, bus: &mut Client) {
        let Ok(h) = bus.state_get(StateKey::Vehicle) else {
            return;
        };
        let state = match h.get("state") {
            Some(Val::Text(t)) => t.clone(),
            _ => String::new(),
        };
        if state != self.vehicle_state {
            if state == "stand-by" {
                self.standby_since = Some(self.now);
            } else {
                self.standby_since = None;
            }
            self.vehicle_state = state;
        }
        self.dbc_updating = match h.get("dbc-updating") {
            Some(Val::Text(t)) => t == "true",
            Some(Val::Bool(b)) => *b,
            _ => false,
        };
    }

    // --------------------------------------------------------------- checking

    /// Channel resolution — settings override, then CLI, then inferred from
    /// the installed version.
    pub fn resolved_channel(&self) -> Option<Channel> {
        effective_channel(&self.live, self.cfg.channel, &self.installed)
    }

    fn check_for_updates(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        self.refresh_installed(bus, dev);
        if self.phase != Phase::Idle || self.gate_window_open() {
            return;
        }
        self.check_for_updates_decision(bus, dev);
    }

    fn check_for_updates_decision(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        let Some(channel) = self.resolved_channel() else {
            return;
        };
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));
        let index = match dev.release_index() {
            Ok(i) => i,
            Err(e) => {
                self.fail(bus, e.download_code(), &format!("release index: {e}"));
                return;
            }
        };
        self.stamp_last_check(bus);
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
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        release: &Release,
    ) {
        // The delta's byte source is the published `.zck` next to the SWU
        // (publisher naming, §1.2).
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
            retry_budget_exhausted: false,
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
    fn availability(&self, bus: &mut Client, tag: &str) -> Availability {
        Availability {
            ble: self.ble_session(bus, tag),
            cdn: !self.zck_url.is_empty(),
            peer: self
                .range
                .as_ref()
                .is_some_and(|backend| backend.peer)
                && peer::allowed(
                    self.cfg.component,
                    peer::MDB_LINK_HOST,
                    self.dbc_updating,
                )
                .is_ok(),
        }
    }

    /// The open phone range session for `tag`, from the `ota` hash the phone link writes.
    fn ble_session(&self, bus: &mut Client, tag: &str) -> Option<ble::Session> {
        let hash = bus.state_get(StateKey::Ota).ok()?;
        let session = ble::Session::from_fields(self.cfg.component, &hash)?;
        session.matches(tag, None, None).then_some(session)
    }

    // ------------------------------------------------------------- failures

    /// A download or install failure: release both phase holds and publish the
    /// code. There is no intermediate artefact to fall back from — the plan is
    /// the release's own delta SWU.
    fn download_failure(&mut self, bus: &mut Client, code: &str, message: &str) {
        self.release_hold(bus, "install");
        self.release_hold(bus, "download");
        self.fail(bus, code, message);
    }

    // --------------------------------------------------------- staged updates

    /// `apply-staged-updates` (`handleApplyStagedUpdates`): discover what was
    /// staged in this component's dir, refuse an ambiguous set whole, and
    /// install at most one SWU through the shared install tail.
    ///
    /// Refused **silently** (no status write) while an update is in flight or
    /// the commit gate is evaluating a pending rootfs: a refusal here must not
    /// look like a failed image to the gate.
    pub(crate) fn apply_staged_updates(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
    ) {
        if self.phase != Phase::Idle || self.gate_window_open() {
            return;
        }
        self.apply_staged_updates_owned(bus, dev);
    }

    fn apply_staged_updates_owned(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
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
                            &format!(
                                "refusing to install quarantined artifact {artifact_name}"
                            ),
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

    /// Publish a staged-drop refusal (`stagedRefusal`). Nothing was installed,
    /// so the status carries the code and the detail, not a lifecycle reset.
    fn staged_refusal(&mut self, bus: &mut Client, code: &str, detail: &str) {
        self.error = Some((code.to_string(), detail.to_string()));
        let _ = self.reporter.set_error(bus, code, detail);
    }

    /// The channel preview (`previewChannel`): answer what a switch to
    /// `channel` would fetch, writing only `preview-*` fields — never `status`
    /// or the update machine. Every early return publishes an explicit
    /// terminal preview status instead of leaving the last answer (or a
    /// forever-`checking` one) in place.
    fn preview_channel(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport, channel: &str) {
        let Some(parsed) = Channel::parse(channel) else {
            // Echo the raw channel back for an invalid request.
            let _ = self.reporter.set_preview_result(
                bus,
                channel,
                PREVIEW_ERROR,
                "",
                0,
                "",
                None,
            );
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

    /// The full/delta decision a preview reports (`previewDownloadPlan`),
    /// without starting a download. `method` is empty when the plan cannot be
    /// determined; `None` bytes means the index carries no plan size.
    fn preview_plan(
        &self,
        channel: Channel,
        release: &Release,
    ) -> (&'static str, Option<u64>) {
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

    fn stamp_last_check(&self, bus: &mut Client) {
        let _ = bus.state_push(
            StateKey::Settings,
            &[(
                setting_last_check_time(self.cfg.component),
                Val::Text(self.now.to_string()),
            )],
        );
    }

    // -------------------------------------------------------------- download

    fn start_download(
        &mut self,
        bus: &mut Client,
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

    fn download_step(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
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

    // -------------------------------------------------------- update sources

    /// `update-from-file:` / `update-from-url:`, with an optional
    /// `#sha256=`/`:sha256:` suffix.
    fn update_from_source(
        &mut self,
        bus: &mut Client,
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
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        source: &str,
        is_file: bool,
    ) {
        let (src, checksum) = parse_update_source(source);
        // `file://` resolves to a local path, accepted by both `ota install`
        // and `update-from-file:`.
        let src = if is_file { local_source_path(&src) } else { src };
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

    // ------------------------------------------------------------ ota install

    /// `ota install <source>` from the CLI. `<source>` is a local path, a
    /// `file://` URL, or an `http(s)://` URL to a `.zck`/`.swu`; it may carry
    /// a `#sha256=`/`:sha256:` suffix, and an optional second line names the
    /// delta `.swu` that pairs with a `.zck`.
    fn ota_install(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport, payload: &str) {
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
        bus: &mut Client,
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
        bus: &mut Client,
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
            self.fail(bus, "invalid-file", &format!("{zck}: the plan carries no bytes"));
            return;
        }
        let Some(swu) = swu.map(str::to_string).or_else(|| sibling_swu(zck)) else {
            self.fail(bus, "invalid-file", &format!("{zck}: no .swu to pair it with"));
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
    fn install_artifact(
        &mut self,
        bus: &mut Client,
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
        let downloaded = if !self.dl_dest.is_empty()
            && artifact == self.dl_dest
            && self.dl_total > 0
        {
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
            // (not on pre-install refusals like missing BLE/CDN capability or
            // exhausted retry budget), then immediately re-index the running
            // slot in the background so the next attempt doesn't scan inline.
            let pre_install_refusal = matches!(
                failure.trigger,
                Some(
                    Trigger::NoDeltaAssets
                        | Trigger::NoRangeCapability
                        | Trigger::RetryBudgetExhausted
                        | Trigger::CdnWithoutRange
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
                let _ = self.reporter.set_pending_reboot(bus, target.as_deref());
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
    fn delta_source_for_local_swu(&self, bus: &mut Client, tag: &str) -> SourceKind {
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
    fn sync_dbc_peer_server(&mut self) {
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

    fn stop_dbc_peer_server(&mut self) {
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
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        artifact: &str,
        dbc_started: bool,
    ) -> Result<TransferStats, backends::DeltaFailure> {
        let backend = self
            .range
            .clone()
            .expect("serve_delta is only called with a range backend");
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
            peer::allowed(
                self.cfg.component,
                peer::MDB_LINK_HOST,
                active_dbc_update,
            )
            .ok()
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
        let mut request = DeltaInstall::new(
            self.cfg.component,
            self.zck_url.clone(),
            backend.cache_root,
        );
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
                    let _ = reporter.set_install_progress(&mut client, pct);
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
    fn maybe_push_reboot(&mut self, bus: &mut Client) {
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
        log::info!("OTA {} activation reboot queued after stand-by gate", self.cfg.component.wire());
    }

    // ------------------------------------------------------------ boot guard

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
        bus: &mut Client,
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
                state.observation.phase, state.needs_reboot(), state.needs_commit()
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
                log::info!("OTA {} bootloader already current", self.cfg.component.wire());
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
        log::info!("OTA {} bootloader changed; waiting for power protection", self.cfg.component.wire());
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
    fn power_observed(&mut self, bus: &mut Client) -> bool {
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
    fn complete_boot_dbc(&mut self, bus: &mut Client) {
        if self.boot_dbc_started
            && bus.queue_send(Q_UPDATE, b"complete-dbc").is_ok() {
                self.boot_dbc_started = false;
            }
    }

    fn abort_boot_before_write(&mut self, bus: &mut Client, message: &str) {
        log::warn!("OTA {} bootloader update aborted: {message}", self.cfg.component.wire());
        self.complete_boot_dbc(bus);
        self.release_hold(bus, "boot");
        self.boot_asset = None;
        // No region write was attempted, so a service restart can safely retry.
        let _ = self.boot_store.clear();
        self.fail(bus, "install-failed", message);
    }

    fn boot_write_step(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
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
        let vehicle = match bus.state_get(StateKey::Vehicle) {
            Ok(vehicle) => vehicle,
            Err(_) => {
                self.abort_boot_before_write(bus, "read vehicle boot safety state failed");
                return;
            }
        };
        let safe = matches!(vehicle.get("state"), Some(Val::Text(s)) if s == "parked" || s == "stand-by");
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
                Component::Dbc => "power-manager/vehicle-service did not acknowledge the boot lifecycle",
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
                // Wait for vehicle-service to process the request, not merely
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
            self.abort_boot_before_write(bus, "boot install status or processed power block unavailable");
            return;
        }
        log::info!("OTA {} writing verified bootloader", self.cfg.component.wire());
        match dev.boot_write() {
            Ok(()) => {
                log::info!("OTA {} bootloader updated and verified", self.cfg.component.wire());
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
                log::warn!("OTA {} bootloader write failed: {e}", self.cfg.component.wire());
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

    // ------------------------------------------------------------ commit gate

    /// Startup recovery: reconstruct the pending install lifecycle from the
    /// durable record and decide, from the **running** version, whether a commit
    /// is owed.
    ///
    /// Redis (here: the bus) is an output of this reconciliation, never its
    /// source: the store is authoritative for pending identity.
    pub(crate) fn recover_pending(&mut self, bus: &mut Client, dev: &mut dyn UpdateTransport) {
        let _ = self.recover_state(bus, dev);
    }

    pub(crate) fn recover_state(
        &mut self,
        bus: &mut Client,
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
        bus: &mut Client,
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

    /// Reconcile a settled rootfs whose committed version differs from the
    /// published `version_id`: adopt the committed version and republish it,
    /// then idle. This is the post-update boot where the publishing link has
    /// not caught up; it prevents the next check from re-installing the
    /// release that is already running. Never overwrites the bus when the
    /// running rootfs itself disagrees with `committed_version`.
    fn reconcile_settled_rootfs(
        &mut self,
        bus: &mut Client,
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
        let _ = bus.state_push(
            key,
            &[("version_id".to_string(), Val::Text(committed.to_string()))],
        );
        self.installed = committed.to_string();
        let _ = self.reporter.set_idle(bus);
    }

    /// The MDB branch of the pending-commit recovery for the pre-reboot case:
    /// distinguish a same-boot service restart (still waiting for the standby
    /// reboot) from a post-reboot return onto the committed slot (U-Boot
    /// auto-rollback before `scootie-update` started, or an unswitched slot) so
    /// the MDB never enters an infinite 3-minute reboot cycle.
    fn mdb_pre_reboot(
        &mut self,
        bus: &mut Client,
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
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        log::warn!(
            "OTA mdb activation of {} returned on committed slot {}; finalizing rollback instead of rebooting again",
            state.observation.pending_artifact,
            state.running_version
        );
        if !state.observation.pending_artifact.is_empty() {
            let _ = self
                .gate_store
                .add_quarantine(&state.observation.pending_artifact);
        }
        let _ = dev.finalize_rollback();
        let index = self.cfg.index_path();
        crate::sourceindex::clear_at(&index);
        crate::sourceindex::clear_pending_at(&index);
        self.index_running_slot();
        let _ = crate::dbcstate::clear(&self.activation_attempt_path);
        self.reporter
            .set_idle(bus)
            .map_err(|e| self.recovery_failed(bus, &format!("publish rolled-back MDB activation: {e}")))?;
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
        bus: &mut Client,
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
            Err(e) => {
                return Err(
                    self.recovery_failed(bus, &format!("read current boot ID: {e}"))
                )
            }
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
                self.recovery_failed(
                    bus,
                    &format!("clear unperformed activation attempt: {e}"),
                )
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

    fn publish_activation_pending(&mut self, bus: &mut Client, state: &UpdateState) {
        let _ = self
            .reporter
            .set_pending_reboot(bus, Some(&state.observation.pending_version));
        self.phase = Phase::PendingReboot;
        self.reboot_manual = Some(false);
        self.reboot_pushed = true;
    }

    /// `finalizeRolledBackActivation`: the activation was attempted in an
    /// earlier boot and the committed rootfs came back. Roll the install record
    /// back **best-effort** (the slot may already be settled), clear the
    /// record, publish idle — and do not reboot.
    fn finalize_rolled_back_activation(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        _state: &UpdateState,
    ) -> Result<(), String> {
        // An already-settled standalone state is not an error here: the boot-ID
        // comparison is the decision, not the CLI's exit status.
        let _ = dev.finalize_rollback();
        let index = self.cfg.index_path();
        crate::sourceindex::clear_at(&index);
        crate::sourceindex::clear_pending_at(&index);
        self.index_running_slot();
        crate::dbcstate::clear(&self.activation_attempt_path).map_err(|e| {
            self.recovery_failed(bus, &format!("clear DBC activation attempt after rollback: {e}"))
        })?;
        self.reporter
            .set_idle(bus)
            .map_err(|e| self.recovery_failed(bus, &format!("publish rolled-back DBC activation: {e}")))?;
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
        bus: &mut Client,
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
            Err(e) => {
                return Err(self.recovery_failed(bus, &format!("read DBC boot ID: {e}")))
            }
        };
        let attempt = crate::dbcstate::ActivationAttempt::new(
            observation.pending_artifact,
            boot_id,
        );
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
        bus: &mut Client,
        dev: &mut dyn UpdateTransport,
        state: &UpdateState,
    ) -> Result<(), String> {
        if state.observation.pending_artifact.is_empty() || state.observation.pending_version.is_empty() {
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
        log::info!("OTA {} commit verified against running artifact", self.cfg.component.wire());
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
        bus: &mut Client,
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
    fn finish_verified_update(
        &mut self,
        bus: &mut Client,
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
    pub(crate) fn recovery_failed(&mut self, bus: &mut Client, message: &str) -> String {
        self.fail(bus, "recovery-failed", message);
        message.to_string()
    }

    // -------------------------------------------------------------- inhibitors

    /// Take the phase hold. The member is the one inhibitor identity on the bus
    /// (`inhibit_member`); pm republishes it in `power-manager:busy-services`
    /// under the same string, and that is what the boot ack below reads.
    pub(crate) fn hold(&mut self, bus: &mut Client, phase: &str) {
        if self.held.contains_key(phase) {
            return;
        }
        let member = inhibit_member(self.cfg.component, phase);
        if bus.set_add(SET_POWER_INHIBITS, &member).is_ok() {
            log::info!("OTA {} power hold acquired phase={phase}", self.cfg.component.wire());
            self.held.insert(phase.to_string(), member);
        } else { log::warn!("OTA {} power hold acquisition failed phase={phase}", self.cfg.component.wire()); }
    }

    pub(crate) fn release_hold(&mut self, bus: &mut Client, phase: &str) {
        if let Some(member) = self.held.remove(phase) {
            match bus.set_remove(SET_POWER_INHIBITS, &member) {
                Ok(_) => log::info!("OTA {} power hold released phase={phase}", self.cfg.component.wire()),
                Err(_) => log::warn!("OTA {} power hold release failed phase={phase}", self.cfg.component.wire()),
            }
        }
    }

    // ------------------------------------------------------------------ error

    pub(crate) fn fail(&mut self, bus: &mut Client, code: &str, message: &str) {
        self.error = Some((code.to_string(), message.to_string()));
        let _ = self.reporter.set_error(bus, code, message);
        self.phase = Phase::Idle;
        // A failure ends the operation: the next command may own the service.
        self.busy = self.boot_dbc_started;
    }

    /// The last published failure, for the harness record.
    pub fn last_error(&self) -> Option<&(String, String)> {
        self.error.as_ref()
    }
}

// ------------------------------------------------------------------- helpers

/// One step of the commit-finish sequence: its message names the step, so a
/// failure leaves the record set and says which step it was.
fn lifecycle_step<T>(result: Result<T, String>, what: &str) -> Result<T, String> {
    result.map_err(|e| format!("{what}: {e}"))
}

/// Validate a release tag against the channel's naming rules
/// (`invalid-release-tag`).
pub fn validate_release_tag(tag: &str, channel: Channel) -> Result<(), String> {
    let ok = match channel {
        Channel::Nightly => tag.starts_with("nightly-"),
        Channel::Testing => tag.starts_with("testing-"),
        Channel::Stable => {
            tag.starts_with('v') || tag.chars().next().is_some_and(|c| c.is_ascii_digit())
        }
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "release tag {tag:?} is not a valid {} tag",
            channel.wire()
        ))
    }
}

/// Compare a candidate release tag against the installed version: a channel
/// switch is always considered newer; within a channel, stable compares
/// numerically while testing/nightly compare by tag.
pub fn is_version_newer(release_tag: &str, installed: &str, channel: Channel) -> bool {
    let ic = infer_channel_from_version(installed);
    let switching = ic.is_some() && ic != Some(channel);
    if switching {
        return true;
    }
    if channel == Channel::Stable {
        return cmp_version(release_tag, installed) > 0;
    }
    release_tag.to_lowercase() > installed.to_lowercase()
}

/// Parse `src[#sha256=<hex>|:sha256:<hex>]` into `(src, Some("sha256:<hex>"))`.
pub fn parse_update_source(source: &str) -> (String, Option<String>) {
    if let Some(idx) = source.find("#sha256=") {
        return (
            source[..idx].to_string(),
            Some(format!("sha256:{}", &source[idx + "#sha256=".len()..])),
        );
    }
    if let Some(idx) = source.find(":sha256:") {
        return (
            source[..idx].to_string(),
            Some(format!("sha256:{}", &source[idx + ":sha256:".len()..])),
        );
    }
    (source.to_string(), None)
}

pub fn filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `file://` URL → the local path it names (`file:///x`, `file://localhost/x`).
/// Anything else is returned unchanged.
fn local_source_path(source: &str) -> String {
    let Some(rest) = source.strip_prefix("file://") else {
        return source.to_string();
    };
    rest.strip_prefix("localhost").unwrap_or(rest).to_string()
}

/// `scootie-<board>-<tag>.{img.zck,swu,full.swu}` → `(board, tag)`. `None`
/// when the name does not follow the publisher's naming, so a mismatch can
/// never be invented from a name that carries no identity.
fn asset_identity(path: &str) -> Option<(String, String)> {
    let name = filename(path);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".full.swu"))
        .or_else(|| name.strip_suffix(".swu"))
        .or_else(|| name.strip_suffix(".zck"))?;
    let rest = stem.strip_prefix("scootie-")?;
    let (board, tag) = rest.split_once('-')?;
    if !matches!(board, "mdb" | "dbc") || tag.is_empty() {
        return None;
    }
    Some((board.to_string(), tag.to_string()))
}

/// The delta `.swu` beside a `.zck` (`x.img.zck` → `x.swu`).
fn sibling_swu(zck: &str) -> Option<String> {
    let name = filename(zck);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".zck"))?;
    let dir = &zck[..zck.len() - name.len()];
    Some(format!("{dir}{stem}.swu"))
}

/// The `.zck` beside a delta `.swu`, when the publisher staged both
/// (`x.swu` → `x.img.zck`).
///
/// A `x.full.swu` deliberately has no pairing: it is the explicit fallback and
/// carries its own image (`type = "raw"`, `compressed = "zstd"`). Pairing it
/// with the sibling `.zck` would route a full install through the delta
/// pipeline — the delta plan, the loopback range server and `method=delta` —
/// while SWUpdate still writes the full image, which reads as a delta in the
/// logs and in `ota:status`.
fn sibling_zck(swu: &str) -> Option<String> {
    let name = filename(swu);
    if name.ends_with(".full.swu") {
        return None;
    }
    let stem = name.strip_suffix(".swu")?;
    let dir = &swu[..swu.len() - name.len()];
    [format!("{dir}{stem}.img.zck"), format!("{dir}{stem}.zck")]
        .into_iter()
        .find(|candidate| std::path::Path::new(candidate).is_file())
}

fn artifact_path(dir: &str, asset_name: &str, tag: &str) -> String {
    if asset_name.is_empty() {
        format!("{dir}/{tag}.swu")
    } else {
        format!("{dir}/{asset_name}")
    }
}

/// Find a single staged DBC `.img.zck` under `<cache_root>/dbc/` for the MDB's
/// peer range server. Returns `None` if absent or ambiguous (more than one).
fn find_staged_dbc_zck(cache_root: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = cache_root.join(Component::Dbc.wire());
    let entries = std::fs::read_dir(dir).ok()?;
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("scootie-dbc-") && name.ends_with(".img.zck") {
            found.push(path);
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
