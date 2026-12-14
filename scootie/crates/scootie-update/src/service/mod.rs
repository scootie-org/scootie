//! The update service: channel checks, downloads, installs, reboots, the boot
//! guard, and the commit gate.
//!
//! Runs as one explicit, deterministic state machine driven by a virtual clock:
//! [`Service::pump`] drains the command queues and diffs watched bus state, and
//! [`Service::advance_to`] executes timers and work that have become due.

mod boot_guard;
mod check;
mod dbc_orchestrate;
mod download;
mod helpers;
mod install;
mod recovery;

pub use dbc_orchestrate::DBC_ACTIVITY_TIMEOUT_MS;
pub use helpers::{filename, is_version_newer, parse_update_source, validate_release_tag};

use std::collections::BTreeMap;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::{
    inhibit_member, update_queue, Bus, CMD_DBC_POWEROFF, Q_DBC_COMMAND, SET_POWER_INHIBITS,
};
use crate::config::{
    effective_check_interval, effective_releases_url, Component, LiveSettings, Method,
    ServiceConfig,
};
#[cfg(test)]
use crate::config::{infer_channel_from_version, Channel};
use crate::device::UpdateTransport;
use crate::status::Reporter;
use crate::swupdate::SourceKind;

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
/// non-manual reboot. Short on purpose: it only absorbs a lock that is
/// immediately followed by an unlock, so the reboot does not race the rider.
pub const STANDBY_REBOOT_MS: u64 = 10_000;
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
/// How long a channel check waits for a synchronised clock before it fetches
/// the release index anyway, and how long it keeps retrying a TLS certificate
/// that is "not valid yet". The DBC boots on its image floor and chrony
/// (`iburst minpoll 2`) steps it from the MDB within a few seconds; a check
/// sent right after unlock would otherwise fail on every certificate issued
/// after the image was built.
pub const CLOCK_SYNC_WAIT_MS: u64 = 30_000;
/// How often a waiting check re-evaluates the clock.
pub const CLOCK_RETRY_MS: u64 = 1_000;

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
    dashboard_power: Option<bool>,
    reboot_manual: Option<bool>,
    pub(crate) reboot_pushed: bool,
    last_reboot_defer_reason: Option<&'static str>,
    /// Active MDB-side watch over a woken DBC check in `stand-by`.
    dbc_watch: Option<dbc_orchestrate::DbcWatch>,
    /// Persistent DBC state cache path (MDB only).
    pub dbc_state_cache_path: std::path::PathBuf,
    last_persisted_dbc: Option<crate::dbcstate::DbcSnapshot>,
    dbc_cache_restore_checked: bool,
    last_preflight_stamp: u64,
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
    /// Per-component activation-attempt record path (MDB or DBC). [`crate::dbcstate`]
    /// owns the file, its schema, and its atomic write. Public so tests and the
    /// harness can point it at scratch space instead of `/data/ota`.
    pub activation_attempt_path: std::path::PathBuf,
    /// The boot-region attempt marker. It ties a write to a boot ID, the
    /// rootfs artifact current when it was armed, and the verified asset
    /// identity, so the retry guard and a commit-gate rollback can discard the
    /// write from the same attempt.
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
    /// Monotonic timestamp when `dbc:command poweroff` was latched; cleared if
    /// the rail cut never arrives within `DBC_POWEROFF_GRACE_MS`.
    dbc_poweroff_at: Option<u64>,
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
    /// Deadline of the current channel check's wait for a synchronised clock
    /// ([`CLOCK_SYNC_WAIT_MS`]); `None` when no check is waiting.
    pub(crate) clock_wait_until: Option<u64>,
    /// When a check waiting for the clock is re-run next.
    pub(crate) check_retry_at: Option<u64>,
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let reporter = Reporter::new(cfg.component);
        let activation_attempt_path = crate::dbcstate::default_path(cfg.component.wire());
        let dbc_state_cache_path = crate::dbcstate::default_cache_path();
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
            dashboard_power: None,
            reboot_manual: None,
            reboot_pushed: false,
            last_reboot_defer_reason: None,
            dbc_watch: None,
            dbc_state_cache_path,
            last_persisted_dbc: None,
            dbc_cache_restore_checked: false,
            last_preflight_stamp: 0,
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
            dbc_poweroff_at: None,
            dbc_activation_retried: false,
            range: None,
            zck_url: String::new(),
            range_blocked: false,
            local_zck: None,
            dbc_peer_server: None,
            pending_finish: None,
            pending_gate_verdict: None,
            clock_wait_until: None,
            check_retry_at: None,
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
    pub fn start(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        log::info!(
            "OTA {} starting; reconciling durable update state",
            self.cfg.component.wire()
        );
        // Clear any crash-orphaned suspend/power inhibitors owned by this
        // component so a previous crash mid-download/install/boot-write cannot
        // permanently block suspend/hibernate.
        for phase in [
            "download",
            "dbc-orchestrate",
            "preparing",
            "install",
            "boot",
            "commit-gate",
        ] {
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
        self.sync_dbc_state_cache(bus);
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
        // Drain stale `dbc:command` messages left in the MDB queue from a prior
        // shutdown/power-cut so they cannot permanently wedge OTA on this boot.
        if self.cfg.component == Component::Dbc {
            let mut drained = 0usize;
            while let Ok(Some(_)) = bus.queue_receive(Q_DBC_COMMAND, NONBLOCKING_MS) {
                drained += 1;
            }
            if drained > 0 {
                log::info!("OTA dbc: drained {drained} stale dbc:command message(s) on startup");
            }
        }
    }

    /// Drain this instance's command queue and diff watched bus state.
    ///
    /// Only `scooter:update:<component>` is consumed here. `start-dbc` /
    /// `complete-dbc` are pushed on `scooter:update` for the MDB vehicle
    /// service, the sole consumer; the update service itself never receives
    /// from that queue.
    pub fn pump(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        self.refresh_settings(bus);
        dev.set_releases_url(&effective_releases_url(&self.live, &self.cfg));
        self.refresh_vehicle(bus);
        self.sync_dbc_state_cache(bus);
        self.sync_dbc_peer_server();
        let queue = update_queue(self.cfg.component);
        while let Ok(Some(payload)) = bus.queue_receive(&queue, NONBLOCKING_MS) {
            let cmd = String::from_utf8_lossy(&payload).into_owned();
            self.handle_command(bus, dev, &cmd);
        }
        // The DBC's clean-halt request (`dbc:command`). scootie-vehicle
        // publishes it before cutting the dashboard rail; this service is the
        // DBC-side consumer. The DBC's OS root is a read-only squashfs, so the
        // durable action is flushing stores and refusing new work.
        if self.cfg.component == Component::Dbc {
            while let Ok(Some(payload)) = bus.queue_receive(Q_DBC_COMMAND, NONBLOCKING_MS) {
                let cmd = String::from_utf8_lossy(&payload).into_owned();
                self.on_dbc_command(bus, &cmd);
            }
        }
    }

    /// Handle one `dbc:command`. Only `poweroff` is produced today; an unknown
    /// payload is ignored rather than guessed at.
    fn on_dbc_command(&mut self, bus: &mut dyn Bus, cmd: &str) {
        if cmd.trim() != CMD_DBC_POWEROFF {
            return;
        }
        self.dbc_poweroff_seen = true;
        self.dbc_poweroff_at = Some(self.now);
        // Nothing new may start in the seconds before the rail goes away.
        self.check_due_ms = u64::MAX;
        self.busy = true;
        if self.phase == Phase::Idle {
            let _ = self.reporter.set_heartbeat(bus, self.now);
        }
        match std::process::Command::new("sync").status() {
            Ok(status) if status.success() => {
                log::info!("OTA dbc: dbc:command poweroff — store synced before the rail cut");
            }
            _ => {
                log::warn!(
                    "OTA dbc: dbc:command poweroff — `sync` failed; the rail cut follows anyway"
                );
            }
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
    /// graceful stop must remove it; a crash leaves it for scootie-vehicle's
    /// watchdog (`install:dbc`) so the rail is never cut mid-write.
    pub fn stop(&mut self, bus: &mut dyn Bus, _dev: &mut dyn UpdateTransport) {
        log::info!(
            "OTA {} stopping phase={:?}",
            self.cfg.component.wire(),
            self.phase
        );
        // No timer may survive the process: the check is the only deadline the
        // service schedules, and the gate tick runs from `advance_work`.
        self.check_due_ms = u64::MAX;
        self.check_retry_at = None;
        self.clock_wait_until = None;
        self.dbc_watch = None;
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
    pub fn advance_to(&mut self, now_ms: u64, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        self.now = now_ms;
        self.pump(bus, dev);
        self.advance_work(bus, dev);
    }

    /// The work the state machine performs for the current instant.
    pub fn advance_work(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
        // If `dbc:command poweroff` arrived (e.g. an aborted shutdown or late
        // stale queue entry) and the rail was never cut within 30 s, release
        // the latch so OTA commands and scheduled checks recover.
        const DBC_POWEROFF_GRACE_MS: u64 = 30_000;
        if let Some(at) = self.dbc_poweroff_at {
            if self.now.saturating_sub(at) >= DBC_POWEROFF_GRACE_MS {
                log::warn!(
                    "OTA dbc: rail cut did not follow dbc:command poweroff after {}s; clearing latch",
                    DBC_POWEROFF_GRACE_MS / 1000
                );
                self.dbc_poweroff_seen = false;
                self.dbc_poweroff_at = None;
                self.busy = self.phase != Phase::Idle;
                let interval = effective_check_interval(&self.live, &self.cfg);
                if interval > 0 && self.check_due_ms == u64::MAX {
                    self.check_due_ms = self.now.saturating_add(interval);
                }
            }
        }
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
        self.advance_dbc_watch(bus);
        match self.phase {
            Phase::Downloading => self.download_step(bus, dev),
            Phase::BootInstalling => self.boot_write_step(bus, dev),
            Phase::PendingReboot => self.maybe_push_reboot(bus),
            Phase::Idle => {}
        }
        // Defer maintenance until vehicle readiness is known and stationary.
        // Once armed, asynchronous guards run on later ticks; no boot write
        // runs while the gate is evaluating a rootfs (the boot-region coupling).
        if self.boot_pending
            && self.phase == Phase::Idle
            && !self.busy
            && !self.gate_window_open()
            && !self.dbc_poweroff_seen
            && matches!(self.vehicle_state.as_str(), "parked" | "stand-by")
            && !(self.cfg.component == Component::Dbc && self.dbc_updating)
        {
            self.boot_pending = false;
            let _ = self.maybe_boot_update(bus, dev);
        }
        // The commit gate's 15 s tick, independent of the phase machine.
        self.advance_commit_gate(bus, dev);
        // A check that is waiting for the clock (see `CLOCK_SYNC_WAIT_MS`).
        if let Some(at) = self.check_retry_at {
            if self.now >= at && !self.busy && !self.dbc_poweroff_seen {
                self.check_retry_at = None;
                self.check_for_updates(bus, dev);
            }
        }
        // The automatic check; manual commands are not gated on this.
        let interval = effective_check_interval(&self.live, &self.cfg);
        if interval > 0 && self.phase == Phase::Idle && self.now >= self.check_due_ms {
            self.check_due_ms = self.now.saturating_add(interval);
            self.check_for_updates(bus, dev);
        }
    }

    // --------------------------------------------------------------- commands

    fn handle_command(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport, cmd: &str) {
        // One update operation owns the service at a time. A command that
        // arrives mid-operation is consumed and ignored — never queued, never
        // applied on top of the running one.
        if !self.begin_operation() {
            log::warn!(
                "OTA {} command rejected: operation already in progress",
                self.cfg.component.wire()
            );
            return;
        }
        let cmd = cmd.trim();
        let kind = match cmd.split(':').next().unwrap_or("") {
            "check-now" => "check-now",
            "preview-channel" => "preview-channel",
            "update-from-file" => "update-from-file",
            "update-from-url" => "update-from-url",
            "ota-install" => "ota-install",
            "apply-staged-updates" => "apply-staged-updates",
            _ => "unknown",
        };
        if kind == "unknown" {
            log::warn!("OTA {} unknown command ignored", self.cfg.component.wire());
        } else {
            log::info!("OTA {} command={kind}", self.cfg.component.wire());
        }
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

    fn refresh_settings(&mut self, bus: &mut dyn Bus) {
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
    fn refresh_installed(&mut self, bus: &mut dyn Bus, dev: &mut dyn UpdateTransport) {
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
        let mut installed =
            crate::version::Installed::from_bus(version.as_deref(), variant.as_deref());
        let running = dev.running_version().ok();
        installed.prefer_running(running.as_deref());
        if !installed.version.is_empty() {
            self.installed = installed.version;
        }
        if !installed.variant.is_empty() {
            self.variant = installed.variant;
        }
    }

    fn refresh_vehicle(&mut self, bus: &mut dyn Bus) {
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
        let next_power = match h.get("dashboard:power") {
            Some(Val::Text(t)) if t == "on" => Some(true),
            Some(Val::Text(t)) if t == "off" => Some(false),
            Some(Val::Bool(b)) => Some(*b),
            _ => self.dashboard_power,
        };
        let powered_off = next_power == Some(false) && self.dashboard_power != Some(false);
        self.dashboard_power = next_power;
        if powered_off {
            self.on_dashboard_power_off(bus);
        }
    }

    // -------------------------------------------------------------- inhibitors

    /// Take the phase hold. The member is the one inhibitor identity on the bus
    /// (`inhibit_member`); pm republishes it in `power-manager:busy-services`
    /// under the same string, and that is what the boot ack below reads.
    pub(crate) fn hold(&mut self, bus: &mut dyn Bus, phase: &str) {
        if self.held.contains_key(phase) {
            return;
        }
        let member = inhibit_member(self.cfg.component, phase);
        if bus.set_add(SET_POWER_INHIBITS, &member).is_ok() {
            log::info!(
                "OTA {} power hold acquired phase={phase}",
                self.cfg.component.wire()
            );
            self.held.insert(phase.to_string(), member);
        } else {
            log::warn!(
                "OTA {} power hold acquisition failed phase={phase}",
                self.cfg.component.wire()
            );
        }
    }

    pub(crate) fn release_hold(&mut self, bus: &mut dyn Bus, phase: &str) {
        if let Some(member) = self.held.remove(phase) {
            match bus.set_remove(SET_POWER_INHIBITS, &member) {
                Ok(_) => log::info!(
                    "OTA {} power hold released phase={phase}",
                    self.cfg.component.wire()
                ),
                Err(_) => log::warn!(
                    "OTA {} power hold release failed phase={phase}",
                    self.cfg.component.wire()
                ),
            }
        }
    }

    // ------------------------------------------------------------------ error

    pub(crate) fn fail(&mut self, bus: &mut dyn Bus, code: &str, message: &str) {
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

#[cfg(test)]
#[path = "../../tests/unit/service.rs"]
mod tests;
