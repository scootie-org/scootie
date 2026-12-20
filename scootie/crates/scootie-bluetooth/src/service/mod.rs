//! The bluetooth service: the nRF52 USOCK link, its 2-minute check-in,
//! vehicle/battery/power state mirroring onto the nRF, and the muxed BLE tunnel
//! (`0xB6`/`0xB7`/`0xB8`/`0xB9`: CBOR CTRL RPCs, TELEM deltas, BULK files, and
//! OTA) over the typed bus.
//!
//! All link negotiation, tunnel framing, telemetry emission, and deadlines live
//! in one explicit, virtual-clock-driven state machine:
//! [`Service::start`] opens the link and runs the init sequence,
//! [`Service::pump`] drains the link and forwards watched bus keys, and
//! [`Service::advance_to`] drives link keepalives, tunnel ticks, and deadlines.
//! Observably identical on-target and deterministic in tests — no hidden
//! background timers.

mod dfu_host;
mod inbound;
mod mirror;
mod ota_host;
mod outbound;
mod rtc;
mod tunnel;

pub use mirror::{mirror_spec, MIRRORED_KEYS, MIRRORED_QUEUES, MIRRORED_SETS};
pub use rtc::{
    ntp_trusted_with, parse_ntp_tracking, pseudo_ntp_reference, MAX_BACKWARD_CORRECTION_S,
    NTP_QUERY_TIMEOUT_MS,
};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{BusError, Client};
use scootie_bus::mirror::StateMirror;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

use crate::bulk::{self, Bulk, Ota};
use crate::cbor::{self, Value};
use crate::consts::*;
use crate::dfu::{self, DfuPlan};
use crate::firmware_update::{FirmwareUpdateConfig, FirmwareUpdater, ProcessRunner, Runner};
use crate::link::{LinkManager, NrfLink};
use crate::mux::{self, Mux, Session};
use crate::ota::dbc_handoff::Handoff;
use crate::shares::{Grant, GrantStore, ShareError};
use crate::telemetry::Telemetry;
use crate::usock::{self, Decoder};

use dfu_host::PendingFlash;
use mirror::MirrorCache;
use ota_host::{clear_owned_inhibitors, clear_published_range_capability};
use outbound::wakeup_seq_from_hash;
use rtc::RtcClockState;
use tunnel::{DbcWait, KeycardWait, OTA_RANGE_POLL_INTERVAL_MS};

pub struct Config {
    /// `--auto-update`: compare the nRF's reported firmware against the shipped
    /// bundle and build the DFU plan when it is older.
    pub auto_update: bool,
    pub firmware_dir: PathBuf,
    pub staging_dir: PathBuf,
    /// File-transfer roots. A missing root lists as empty.
    pub log_bundles_dir: PathBuf,
    pub ble_inbox_dir: PathBuf,
    /// The DFU tool the updater execs.
    pub nrfupdate_script: PathBuf,
    pub serial_device: String,
    /// `--data-dir`: grant store and other tunnel state (`/data/ble`).
    pub data_dir: PathBuf,
    /// `--grants-file`: defaults to `<data-dir>/grants.json`.
    pub grants_file: Option<PathBuf>,
    /// MDB root-password persistence paths and SSH restart toggle.
    pub root_password: crate::root_password::RootPasswordPaths,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            auto_update: true,
            firmware_dir: PathBuf::from(DEFAULT_FIRMWARE_DIR),
            staging_dir: PathBuf::from(DEFAULT_STAGING_DIR),
            log_bundles_dir: PathBuf::from(DEFAULT_LOG_BUNDLES_DIR),
            ble_inbox_dir: PathBuf::from(DEFAULT_BLE_INBOX_DIR),
            nrfupdate_script: PathBuf::from(DEFAULT_NRFUPDATE_SCRIPT),
            serial_device: DEFAULT_SERIAL_DEVICE.to_string(),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            grants_file: None,
            root_password: crate::root_password::RootPasswordPaths::default(),
        }
    }
}

/// The service refused to come up. The binary exits FATAL on this — in
/// particular it never opens the UART.
#[derive(Debug)]
pub struct StartError(pub String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Fault code 2 in group `ble`: the nRF52 init sequence is incomplete.
const NRF_INIT_FAULT_CODE: &str = "2";

const RPC_GUEST_PASS_CREATE: &str = "cloud.guest_pass.create";
const RPC_GUEST_PASS_REVOKE: &str = "cloud.guest_pass.revoke";

type BootloaderProbe = Box<dyn FnMut(&mut dyn NrfLink) -> Result<u32, String>>;

/// Service configuration, virtual clock, startup/fatal flags, and current frame origin.
struct Lifecycle {
    cfg: Config,
    now_ms: u64,
    /// When the nRF turned the rails on; `None` = the service's own start.
    boot_ms: Option<u64>,
    started: bool,
    /// A fatal incompatibility was published: every later tick is a no-op, so
    /// the process cannot restart the init loop while the supervisor can still
    /// stop it.
    fatal: bool,
    /// Who the frame currently being dispatched came from. Set and cleared in
    /// exactly one place, [`Service::handle_frame`].
    frame_origin: Origin,
}

/// USOCK serial framing, baud negotiation, check-in, host-session handshake,
/// and link/init fault latches.
struct NrfSession {
    decoder: Decoder,
    /// The negotiated USOCK link.
    link: LinkManager,
    /// Last `ble.link-baud`/`link-caps` published, so only changes hit the bus.
    link_status_seen: (u32, u32),
    checkin_sent_at: Option<u64>,
    /// Last nRF reset resync; the firmware re-sends RESET_INFO every 10 s until
    /// ACKed, so re-initialise at most once per `RESET_RESYNC_DEBOUNCE_MS`.
    last_resync_ms: Option<u64>,
    /// A nonce forced by the harness; production draws a random one.
    host_nonce: Option<i32>,
    /// The nonce written in the init frame, until the ACK arrives or expires.
    pending_host_nonce: Option<i32>,
    host_session_deadline_ms: u64,
    /// Capabilities the nRF granted (0 until a matching ACK).
    host_capabilities: i32,
    /// `ble`/1 is currently raised for a serial/link failure.
    serial_fault: bool,
    /// `ble`/2 is currently raised for an incomplete init sequence.
    nrf_init_fault: bool,
    /// The first frame failure of the last init sequence, for the fault text.
    nrf_init_error: Option<String>,
}

/// Phone-facing muxed BLE tunnel: session, security, telemetry, BULK files,
/// share grants, and keycard pairing-window tap state.
struct PhoneTunnel {
    /// The BLE tunnel mux: fragments, windows, credits, LINK frames.
    mux: Mux,
    /// The current phone session (path, role, scopes, MTU).
    session: Session,
    /// The connection's `SEC_CHANGED` (sm, lv, bonded); ownership comes from
    /// here, never from `CONNECTED`.
    sec: (u8, u8, u8),
    /// The caps gate ran once; a peer without LINK_CAP_TUNNEL is not retried
    /// every tick.
    caps_gate_done: bool,
    /// `LINK_CAPS & 0x10` was seen: the tunnel may carry traffic.
    tunnel_ready: bool,
    /// TELEM registry, subscriptions and emission.
    telemetry: Telemetry,
    /// BULK file sessions.
    bulk: Bulk,
    /// `ble-files` is currently in `power:inhibits` for a live BULK session.
    bulk_inhibited: bool,
    /// Share grants.
    shares: GrantStore,
    /// Monotonic effective wall clock `(epoch_s, observed_now_ms)` for share
    /// grant creation/redemption/expiry checks so wall-clock rollbacks cannot
    /// extend or resurrect grants.
    grant_clock: Option<(u64, u64)>,
    /// The `Keycard.tap` value that last armed the bootstrap window, so a
    /// poller re-sending an unchanged hash does not re-arm it.
    keycard_armed_tap: Option<String>,
}

/// Bus-mirroring caches, command-queue drain state, deferred waits, LTC status,
/// and control-board battery fault latches.
struct BusBridge {
    /// Optional push-based in-memory mirror of broker state keys, sets, and
    /// queue readiness (`Q_BLUETOOTH`).
    mirror: Option<MirrorCache>,
    /// Last forwarded `(value, write generation)` per watched field. Keying on
    /// the generation too means two identical back-to-back writes are both
    /// forwarded instead of the second being swallowed as a duplicate.
    seen: BTreeMap<String, (String, u64)>,
    /// Whether the startup `Q_BLUETOOTH` drain has executed once.
    q_bluetooth_initial_drained: bool,
    /// A `system.dbc_power` wait is polling the dashboard state.
    dbc_wait: Option<DbcWait>,
    /// One outstanding keycard command, awaiting `Keycard.command-result`.
    keycard_wait: Option<KeycardWait>,
    /// A phone LTC command is on the wire, so the nRF's answer is its reply.
    ltc_pending: bool,
    /// Last LTC4020 answer the nRF reported; `system.ltc` returns it.
    ltc_status: String,
    /// Active `cb-battery` alert code, so a replaced alert is cleared.
    cb_alert: Option<&'static str>,
    /// Active `cb-battery` protection/battery fault code.
    cb_fault: Option<&'static str>,
}

/// OTA tunnel receiver, DBC bundle handoff, and serial nRF52 DFU updater state.
struct UpdateState {
    plan: Option<DfuPlan>,
    /// The OTA adapter over the existing receiver.
    ota_tunnel: Ota,
    /// The DBC bundle handoff: lock claim, heartbeat and transfer worker.
    dbc_handoff: Handoff,
    /// MDB-side DBC power/lifecycle hold for an open BLE map range session.
    map_dbc_hold: tunnel::MapDbcHold,
    /// Last `ota` install field relayed, so only changes reach the phone.
    ota_seen: BTreeMap<String, String>,
    /// The nRF DFU updater and its process/clock seams.
    firmware: FirmwareUpdater,
    fw_runner: Box<dyn Runner>,
    /// Real (not virtual) waits during a flash; tests advance the clock only.
    fw_real_sleeps: bool,
    /// Test seam replacing the bootloader SLIP probe at startup.
    bootloader_probe: Option<BootloaderProbe>,
    /// A flash was requested; it starts on the next tick so neither the frame
    /// handler nor the command consumer blocks on the tool.
    pending_flash: Option<PendingFlash>,
}

/// Suspend/resume wake-sequence tracking for post-wake stream and link recovery.
struct WakeRecovery {
    /// Highest `power-manager:wakeup-seq` processed for post-wake recovery.
    last_wakeup_seq: u64,
    /// True once the data stream or fast link was torn down for suspend or
    /// hibernation, so the next `"running"` state re-enables the stream and
    /// renegotiates. False at boot and after recovery completes, preventing
    /// resyncs (`self.bridge.seen.clear()`) from re-entering post-wake recovery
    /// in a loop when `wakeup-seq` is absent.
    needs_wake_recovery: bool,
    /// The `wakeup-seq` value whose post-wake stream/link recovery already ran,
    /// preventing duplicate recovery when `"running"` is also observed for the
    /// same wake. Cleared on `"suspending"` / `"suspending-imminent"`.
    wake_recovered_seq: Option<u64>,
}

pub struct Service {
    lifecycle: Lifecycle,
    nrf: NrfSession,
    phone: PhoneTunnel,
    bridge: BusBridge,
    update: UpdateState,
    wake: WakeRecovery,
    /// Retained-clock (nRF RTC), NTP/GPS trusted-time monitor, and hwclock state.
    rtc: RtcClockState,
}

impl Service {
    pub fn new(cfg: Config) -> Service {
        let bulk = Bulk::new(
            vec![
                bulk::Root {
                    name: "logs",
                    dir: cfg.log_bundles_dir.clone(),
                    writable: false,
                },
                bulk::Root {
                    name: "inbox",
                    dir: cfg.ble_inbox_dir.clone(),
                    writable: true,
                },
                bulk::Root {
                    name: "data",
                    dir: cfg.data_dir.clone(),
                    writable: true,
                },
            ],
            mux::DEFAULT_MAX_FRAGMENT,
        );
        let ota_tunnel = Ota::new(cfg.staging_dir.clone());
        let grants_file = cfg
            .grants_file
            .clone()
            .unwrap_or_else(|| cfg.data_dir.join(GRANTS_FILE));
        let firmware = FirmwareUpdater::new(FirmwareUpdateConfig {
            firmware_dir: cfg.firmware_dir.clone(),
            nrfupdate_script: cfg.nrfupdate_script.clone(),
            serial_device: cfg.serial_device.clone(),
            ..FirmwareUpdateConfig::default()
        });
        let rtc = RtcClockState::new();
        let initial_wall_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .max(rtc::read_hwclock_stamp(&rtc.hwclock_stamp).unwrap_or(0));
        let telemetry = Telemetry::new().unwrap_or_else(|e| {
            log::error!("compiled-in telemetry registry failed to load: {e}");
            Telemetry::empty()
        });
        let shares = GrantStore::load(grants_file.clone(), initial_wall_s).unwrap_or_else(|e| {
            log::error!("grants store unavailable: {e}");
            GrantStore::empty(grants_file, initial_wall_s)
        });
        Service {
            lifecycle: Lifecycle {
                cfg,
                now_ms: 0,
                boot_ms: None,
                started: false,
                fatal: false,
                frame_origin: Origin::Local,
            },
            nrf: NrfSession {
                decoder: Decoder::new(),
                link: LinkManager::new(),
                link_status_seen: (LINK_BAUD_DEFAULT, 0),
                checkin_sent_at: None,
                last_resync_ms: None,
                host_nonce: None,
                pending_host_nonce: None,
                host_session_deadline_ms: 0,
                host_capabilities: 0,
                serial_fault: false,
                nrf_init_fault: false,
                nrf_init_error: None,
            },
            phone: PhoneTunnel {
                mux: Mux::new(),
                session: Session::new(PATH_OWNER, crate::shares::scooter_id(), 23),
                sec: (0, 0, 0),
                caps_gate_done: false,
                tunnel_ready: false,
                telemetry,
                bulk,
                bulk_inhibited: false,
                shares,
                grant_clock: None,
                keycard_armed_tap: None,
            },
            bridge: BusBridge {
                mirror: None,
                seen: BTreeMap::new(),
                q_bluetooth_initial_drained: false,
                dbc_wait: None,
                keycard_wait: None,
                ltc_pending: false,
                ltc_status: "unknown".to_string(),
                cb_alert: None,
                cb_fault: None,
            },
            update: UpdateState {
                plan: None,
                ota_tunnel,
                dbc_handoff: Handoff::new(),
                map_dbc_hold: tunnel::MapDbcHold::default(),
                ota_seen: BTreeMap::new(),
                firmware,
                fw_runner: Box::new(ProcessRunner),
                fw_real_sleeps: true,
                bootloader_probe: None,
                pending_flash: None,
            },
            wake: WakeRecovery {
                last_wakeup_seq: 0,
                needs_wake_recovery: false,
                wake_recovered_seq: None,
            },
            rtc,
        }
    }

    /// Register a wake callback invoked when asynchronous background work
    /// (such as the non-blocking `chronyc` probe) completes.
    pub fn set_wake_callback(&mut self, wake: scootie_bus::mirror::WakeCallback) {
        self.rtc.async_ntp.set_wake(wake);
    }

    /// Attach a push-based [`StateMirror`] so timer-loop reads (`state_get`,
    /// `state_get_gen`, `set_all`) are served from memory without broker RPCs.
    pub fn attach_mirror(&mut self, mirror: StateMirror) {
        self.bridge.mirror = Some(MirrorCache::new(mirror));
    }

    /// Stop and drop any attached [`StateMirror`].
    pub fn detach_mirror(&mut self) {
        self.bridge.mirror = None;
    }

    /// Current generation of the attached [`StateMirror`], or `0` if none.
    pub fn mirror_generation(&self) -> u64 {
        self.bridge
            .mirror
            .as_ref()
            .map_or(0, MirrorCache::generation)
    }

    /// Block until the attached [`StateMirror`] advances past `since_gen` or
    /// `timeout` elapses (falls back to `std::thread::sleep` if no mirror is
    /// attached).
    pub fn wait_for_mirror_change(&self, since_gen: u64, timeout: Duration) {
        match &self.bridge.mirror {
            Some(cache) => {
                let _ = cache.wait_change(since_gen, timeout);
            }
            None => std::thread::sleep(timeout),
        }
    }

    pub(super) fn state_mirror(&self) -> Option<&StateMirror> {
        self.bridge.mirror.as_ref().map(MirrorCache::mirror)
    }

    pub(super) fn read_state(&self, bus: &mut Client, key: StateKey) -> Result<Hash, BusError> {
        if let Some(hash) = self.bridge.mirror.as_ref().and_then(|m| m.state_get(key)) {
            return Ok(hash);
        }
        bus.state_get(key)
    }

    pub(super) fn read_state_gen(
        &mut self,
        bus: &mut Client,
        key: StateKey,
    ) -> Result<(Hash, BTreeMap<String, u64>), BusError> {
        if let Some(pair) = self
            .bridge
            .mirror
            .as_mut()
            .and_then(|m| m.state_get_gen(key))
        {
            return Ok(pair);
        }
        bus.state_get_gen(key)
    }

    /// Force the host-session nonce (the harness scripts the nRF's ACK).
    pub fn set_host_session_nonce(&mut self, nonce: i32) {
        self.nrf.host_nonce = Some(nonce);
    }

    /// Force the retained-clock request token (a test scripts the reply).
    #[doc(hidden)]
    pub fn set_rtc_token(&mut self, token: u64) {
        self.rtc.token = Some(token);
    }

    /// Replace the wall clock read (plausibility and "already current" checks).
    #[doc(hidden)]
    pub fn set_epoch_source(&mut self, source: impl Fn() -> i64 + 'static) {
        self.rtc.epoch_source = Box::new(source);
        let initial_s = (self.rtc.epoch_source)().max(0) as u64;
        self.phone.shares.reset_volatile_floor(initial_s);
        self.phone.grant_clock = None;
    }

    /// Replace the system-clock write; unprivileged tests record the calls.
    #[doc(hidden)]
    pub fn set_clock_setter(&mut self, setter: impl FnMut(i64) -> Result<(), String> + 'static) {
        self.rtc.clock_setter = Some(Box::new(setter));
    }

    /// Override the on-disk synthetic clock stamp path (default `/data/scootie/hwclock`).
    #[doc(hidden)]
    pub fn set_hwclock_stamp(&mut self, path: impl Into<PathBuf>) {
        self.rtc.hwclock_stamp = path.into();
    }

    /// Test seam: drive link-manager edges the run loop cannot reach directly.
    #[doc(hidden)]
    pub fn link_manager_mut(&mut self) -> &mut LinkManager {
        &mut self.nrf.link
    }

    /// Host capabilities negotiated by the init handshake; bit 0 is external
    /// temperature streaming.
    pub fn host_capabilities(&self) -> i32 {
        self.nrf.host_capabilities
    }

    /// The first init-frame failure of the last sequence, while `ble`/2 is up.
    pub fn init_fault(&self) -> Option<&str> {
        self.nrf.nrf_init_error.as_deref()
    }

    /// The negotiated link state (current baud rate and capability bitmask).
    pub fn link_manager(&self) -> &LinkManager {
        &self.nrf.link
    }

    pub fn now_ms(&self) -> u64 {
        self.lifecycle.now_ms
    }

    /// The nRF's rails came up at `ms` — the 2-minute boot-up timer starts here.
    pub fn set_boot_ms(&mut self, ms: u64) {
        self.lifecycle.boot_ms = Some(ms);
    }

    /// `start_at + 120 s`: the moment the nRF52 power-cycles the board if it has
    /// not seen a `VERSION` request.
    pub fn checkin_deadline_ms(&self) -> u64 {
        self.lifecycle.boot_ms.unwrap_or(self.lifecycle.now_ms) + CHECKIN_DEADLINE_MS
    }

    pub fn checkin_sent(&self) -> bool {
        self.nrf.checkin_sent_at.is_some()
    }

    /// Earliest armed deadline (link negotiation/keepalive, check-in, retained
    /// clock reply, DBC wait poll, trusted-time sample). The service also polls
    /// the bus every pass, bounded by the bin's idle cap.
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.nrf.link.next_deadline(),
            self.rtc.trusted_time_next_ms,
            self.rtc
                .async_ntp
                .is_in_flight()
                .then(|| self.lifecycle.now_ms.saturating_add(100)),
            self.rtc.pending.map(|_| self.rtc.deadline_ms),
            self.bridge.dbc_wait.as_ref().map(|w| w.next_poll_ms),
            self.phone.mux.next_deadline(),
            self.phone.telemetry.next_deadline(),
            (self.lifecycle.started && !self.checkin_sent()).then_some(self.checkin_deadline_ms()),
            self.update.ota_tunnel.receiver.range_session().map(|_| {
                self.lifecycle
                    .now_ms
                    .saturating_add(OTA_RANGE_POLL_INTERVAL_MS)
            }),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn dfu_plan(&self) -> Option<&DfuPlan> {
        self.update.plan.as_ref()
    }

    /// A fatal incompatibility was published; the service is parked.
    pub fn is_fatal(&self) -> bool {
        self.lifecycle.fatal
    }

    /// Test/diagnostic access to the share store (revoke a live session).
    pub fn shares_mut(&mut self) -> &mut GrantStore {
        &mut self.phone.shares
    }

    /// The BULK file sessions.
    pub fn bulk(&self) -> &Bulk {
        &self.phone.bulk
    }

    /// The tunnel mux (window/credit state).
    pub fn mux(&self) -> &Mux {
        &self.phone.mux
    }

    /// The current phone session.
    pub fn session(&self) -> &Session {
        &self.phone.session
    }

    /// Test seam: construct the session shape HELLO cannot produce (e.g. an
    /// owner role on the share path) so a path precondition is provable.
    #[doc(hidden)]
    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.phone.session
    }

    /// `LINK_CAPS & 0x10` was seen; the tunnel may carry traffic.
    pub fn tunnel_ready(&self) -> bool {
        self.phone.tunnel_ready
    }

    /// Replace the DFU process runner; tests script the tool's outcomes.
    #[doc(hidden)]
    pub fn set_firmware_runner(&mut self, runner: Box<dyn Runner>) {
        self.update.fw_runner = runner;
    }

    /// Make the updater's waits advance the service clock without sleeping.
    /// The board uses real waits (a reboot really takes 20 s).
    #[doc(hidden)]
    pub fn set_virtual_firmware_sleeps(&mut self) {
        self.update.fw_real_sleeps = false;
    }

    /// Replace the bootloader SLIP probe run at startup.
    #[doc(hidden)]
    pub fn set_bootloader_probe(
        &mut self,
        probe: impl FnMut(&mut dyn NrfLink) -> Result<u32, String> + 'static,
    ) {
        self.update.bootloader_probe = Some(Box::new(probe));
    }

    /// Replace the NTP trust probe (`chronyc tracking`); tests disable or
    /// script it so host `chronyd` state never leaks into deterministic runs.
    #[doc(hidden)]
    pub fn set_ntp_probe(&mut self, probe: impl FnMut() -> bool + 'static) {
        self.rtc.custom_ntp_probe = Some(Box::new(probe));
    }

    /// Start the service: verify bus connectivity first, open the UART, run
    /// the init sequence (carrying the check-in), and push initial state.
    pub fn start(
        &mut self,
        now_ms: u64,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), StartError> {
        self.lifecycle.now_ms = now_ms;
        self.lifecycle.started = true;

        // Reach the bus BEFORE opening the UART; if the bus is unreachable,
        // exit FATAL so the UART stays shut and the nRF's boot watchdog can fire.
        if let Err(e) = bus.status() {
            return Err(StartError(format!(
                "datastore/bus unreachable before opening the UART: {e}"
            )));
        }
        Self::register_rpc_handlers(bus);
        self.publish_access(bus);

        // Clear any `ble-files`/`ble-ota`/`ble-dfu` inhibitors orphaned by a
        // previous crash before opening the UART or running DFU recovery.
        clear_owned_inhibitors(bus, self.state_mirror());
        // Seed the monotonic wake counter from the bus so a restart after prior
        // wakes does not spuriously double-trigger post-wake recovery; the first
        // wake on a fresh boot (absent -> "1") still triggers recovery.
        self.wake.last_wakeup_seq = self
            .read_state(bus, StateKey::PowerManager)
            .ok()
            .and_then(|hash| wakeup_seq_from_hash(&hash))
            .unwrap_or(0);
        self.wake.needs_wake_recovery = false;
        self.wake.wake_recovered_seq = None;

        log::info!("bus ready; opening the USOCK link");
        link.open()
            .map_err(|e| StartError(format!("opening the nRF52 USOCK port: {e}")))?;

        // Bootstrap recovery: a bootloader answering the SLIP probe means the
        // application is not running. Probe before any USOCK frame — a
        // bootloader cannot answer one, and application replies would corrupt
        // the SLIP read. A failed or absent probe is the normal case.
        let probe_timeout = self.update.firmware.config().probe_timeout_ms;
        let probe = match self.update.bootloader_probe.as_mut() {
            Some(probe) => probe(link),
            None => link.probe_bootloader_version(probe_timeout),
        };
        if let Ok(version) = probe {
            log::warn!("nRF bootloader answered at startup (BL version {version}); recovering");
            self.recover_from_dfu(bus, link);
        }

        self.init_sequence(bus, link);
        // A post-init state push that cannot be written is not fatal: the
        // per-field watcher logs it and keeps running, and the link failure
        // surfaces as the serial fault. `start` fails only on bus/link open.
        if let Err(e) = self.forward_watched(bus, link) {
            self.report_serial_fault(bus, Some(&e));
        }
        // A restart begins with no advertised range source: the broker keeps
        // the previous instance's `ota.range-*` fields across a process restart.
        clear_published_range_capability(bus);
        // Re-initialisation finished; start baud negotiation.
        self.nrf.link.start_negotiation(self.lifecycle.now_ms, link);
        // Wait 5 s after startup before the first trusted-time sample.
        self.rtc.trusted_time_next_ms = Some(self.lifecycle.now_ms + TRUSTED_TIME_INITIAL_DELAY_MS);
        Ok(())
    }

    /// Graceful shutdown: stop accepting work, disable the nRF's data stream,
    /// then leave the port at the 115200 boot baud so an s6 restart
    /// initialises a quiet, retuned link instead of writing 115200 into a
    /// 1 Mbaud peer. The BAUD_SET stays behind the stream-disable frame by
    /// one 50 ms pace; the local reopen itself writes nothing. Idempotent: a
    /// stopped link is already silent.
    pub fn shutdown(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        // Cancel any pending `dbc:*-wait` and release live bulk inhibitors.
        self.release_bulk(bus, link);
        if self.nrf.link.stopped() {
            return;
        }
        self.nrf.link.stop();
        if self
            .w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)
            .is_ok()
        {
            // Keep BAUD_SET behind the stream-disable frame.
            link.pace(INIT_FRAME_SPACING_MS);
        }
        if self.nrf.link.current_baud() != LINK_BAUD_DEFAULT {
            // The rate is a 32-bit CBOR integer (115200 does not fit a u16).
            let payload = cbor::encode(
                T_LINK,
                S_LINK_BAUD_SET,
                &Value::U64(LINK_BAUD_DEFAULT as u64),
            );
            if let Ok(frame) = usock::try_encode_frame(T_LINK as u8, &payload) {
                let _ = link.write(&frame);
            }
            link.pace(LINK_REOPEN_DELAY_MS);
            // Wire-silent local reopen: `reopen_default` also records the new
            // negotiated rate in the manager.
            self.nrf.link.downshift_for_suspend(link);
        }
    }

    /// The 7-frame nRF52 init sequence, including the `VERSION` request that
    /// keeps the board alive. A write failure on one frame is logged and the
    /// sequence continues; the first failure raises `ble`/2, and a later clean
    /// sequence clears it. Returns whether all seven frames went out.
    fn init_sequence(&mut self, bus: &mut Client, link: &mut dyn NrfLink) -> bool {
        fn note(first: &mut Option<String>, result: Result<(), String>) {
            if let Err(e) = result {
                log::warn!("nRF52 init frame failed: {e}");
                if first.is_none() {
                    *first = Some(e);
                }
            }
        }

        // Replies from the previous UART session must not be accepted while a
        // new init sequence is in progress.
        self.invalidate_rtc_request();

        let mut first_error: Option<String> = None;
        // 1. disable data streaming
        note(
            &mut first_error,
            self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0),
        );
        self.init_pace(link);
        // 2. request the BLE firmware version — THE CHECK-IN — and negotiate
        //    optional host capabilities in the same frame. The nRF clears its
        //    2-minute boot-up timer on this frame and only on this frame.
        let nonce = self.nrf.host_nonce.unwrap_or_else(new_host_session_nonce);
        self.nrf.host_capabilities = 0;
        self.nrf.pending_host_nonce = Some(nonce);
        self.nrf.host_session_deadline_ms = self.lifecycle.now_ms + HOST_SESSION_ACK_TIMEOUT_MS;
        let host_session = self.w_host_session(link, nonce);
        if host_session.is_ok() {
            self.nrf.checkin_sent_at = Some(self.lifecycle.now_ms);
        }
        note(&mut first_error, host_session);
        self.init_pace(link);
        // 3. publish the MDB version (the nRF does not re-request it)
        if let Some(v) = self.version_mdb(bus) {
            note(
                &mut first_error,
                self.w_text(link, T_SCOOTER_INFO, S_INFO_SOFTWARE_VERSION, &v),
            );
        }
        self.init_pace(link);
        // 4. request the BLE MAC address
        note(
            &mut first_error,
            self.w_u16(link, T_BLE_PARAM, S_BLE_PARAM_MAC, 0),
        );
        self.init_pace(link);
        // 5. enable data streaming
        note(
            &mut first_error,
            self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 1),
        );
        self.init_pace(link);
        // 6. sync the data stream
        note(
            &mut first_error,
            self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_SYNC, 1),
        );
        self.init_pace(link);
        // 7. start advertising without whitelisting
        note(
            &mut first_error,
            self.w_u16(link, T_BLE_COMMAND, CMD_ADV_RESTART_NO_WHITELIST, 0),
        );

        match first_error.as_deref() {
            Some(e) => {
                log::error!("nRF52 init sequence incomplete: {e}");
                self.report_init_fault(bus, Some(e));
                false
            }
            None => {
                self.report_init_fault(bus, None);
                true
            }
        }
    }

    /// The 50 ms pause between init frames. The virtual clock advances by the
    /// same interval, and the transport decides whether that is a real sleep
    /// (board) or a clock step (harness).
    fn init_pace(&mut self, link: &mut dyn NrfLink) {
        link.pace(INIT_FRAME_SPACING_MS);
        self.lifecycle.now_ms += INIT_FRAME_SPACING_MS;
    }

    fn register_rpc_handlers(bus: &mut Client) {
        for method in [RPC_GUEST_PASS_CREATE, RPC_GUEST_PASS_REVOKE] {
            if let Err(e) = bus.rpc_register(method) {
                log::warn!("registering bus rpc {method} failed: {e}");
            }
        }
    }

    fn drain_bus_rpcs(&mut self, bus: &mut Client) {
        loop {
            match bus.try_next_invoke() {
                Ok(Some(invoke)) => {
                    let (payload, error) =
                        self.handle_bus_rpc(bus, &invoke.method, &invoke.payload);
                    if let Err(e) = bus.rpc_reply(invoke.call_id, &payload, &error) {
                        log::warn!("replying to bus rpc {} failed: {e}", invoke.method);
                    }
                }
                Ok(None) => break,
                Err(e) if e.is_idle() => break,
                Err(e) => {
                    log::warn!("polling bus rpc invokes failed: {e}");
                    break;
                }
            }
        }
    }

    fn handle_bus_rpc(
        &mut self,
        bus: &mut Client,
        method: &str,
        payload: &[u8],
    ) -> (Vec<u8>, String) {
        match method {
            RPC_GUEST_PASS_CREATE => match self.bus_guest_pass_create(bus, payload) {
                Ok(reply) => (reply, String::new()),
                Err(error) => (Vec::new(), error),
            },
            RPC_GUEST_PASS_REVOKE => match self.bus_guest_pass_revoke(bus, payload) {
                Ok(reply) => (reply, String::new()),
                Err(error) => (Vec::new(), error),
            },
            _ => (Vec::new(), "unknown method".to_string()),
        }
    }

    fn bus_guest_pass_create(
        &mut self,
        bus: &mut Client,
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        let value: serde_json::Value =
            serde_json::from_slice(payload).map_err(|_| "invalid json".to_string())?;
        if !value.is_object() {
            return Err("invalid json".to_string());
        }
        let scope = value
            .get("scope")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "invalid scope".to_string())?;
        let scope = u16::try_from(scope).map_err(|_| "invalid scope".to_string())?;
        let ttl_s = value
            .get("ttl_s")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "invalid ttl_s".to_string())?;
        if !(60..=2_592_000).contains(&ttl_s) {
            return Err("invalid ttl_s".to_string());
        }
        let label = match value.get("label") {
            None | Some(serde_json::Value::Null) => "Guest Pass".to_string(),
            Some(serde_json::Value::String(label)) => {
                let trimmed = label.trim();
                if trimmed.is_empty() {
                    return Err("invalid label".to_string());
                }
                trimmed.to_string()
            }
            Some(_) => return Err("invalid label".to_string()),
        };
        if label.chars().count() > 80 {
            return Err("invalid label".to_string());
        }
        let entropy =
            crate::rpc::random_entropy().map_err(|_| "random source unavailable".to_string())?;
        let now_s = self.effective_grant_now_s();
        let grant = self
            .phone
            .shares
            .create(scope, ttl_s as u32, &label, now_s, entropy)
            .map_err(share_error_text)?;
        self.publish_access(bus);
        let code = grant_code(&grant);
        let reply = format!(
            r#"{{"grant":{},"code":{}}}"#,
            grant_json(&grant),
            serde_json::Value::String(code)
        );
        Ok(reply.into_bytes())
    }

    fn bus_guest_pass_revoke(
        &mut self,
        bus: &mut Client,
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        let value: serde_json::Value =
            serde_json::from_slice(payload).map_err(|_| "invalid json".to_string())?;
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "invalid id".to_string())?;
        self.phone.shares.revoke(id).map_err(share_error_text)?;
        self.publish_access(bus);
        Ok(b"{}".to_vec())
    }

    /// Publish the secret-free grant projection to `StateKey::Access`, pushing
    /// only changed/new `grant.*` fields and clearing stale ones.
    fn publish_access(&mut self, bus: &mut Client) {
        let mut desired = BTreeMap::new();
        for grant in self.phone.shares.grants() {
            desired.insert(format!("grant.{}", grant.id_hex()), grant_json(grant));
        }
        let current = bus.state_get(StateKey::Access).unwrap_or_default();
        let mut fields: Vec<(String, Val)> = Vec::new();
        for (key, value) in &desired {
            if current.get(key).map(|v| v.to_string()).as_deref() != Some(value.as_str()) {
                fields.push((key.clone(), Val::Text(value.clone())));
            }
        }
        for key in current.keys() {
            if key.starts_with("grant.") && !desired.contains_key(key) {
                fields.push((key.clone(), Val::Absent));
            }
        }
        if fields.is_empty() {
            return;
        }
        if let Err(e) = bus.state_push(StateKey::Access, &fields) {
            log::warn!("publishing access projection failed: {e}");
        }
    }

    /// Drain the link and forward bus state. Called by the run loop.
    pub fn pump(&mut self, bus: &mut Client, link: &mut dyn NrfLink) -> Result<(), String> {
        if self.lifecycle.fatal {
            return Ok(());
        }
        // Drain any buffered broker notifications before inbound USOCK handlers
        // issue synchronous bus RPCs (e.g. cb-battery state_push).
        self.drain_bus_rpcs(bus);
        self.drain_bus_notifications(bus);
        let mut frames = Vec::new();
        while let Some(chunk) = link.read().map_err(|e| e.to_string())? {
            if chunk.is_empty() {
                break;
            }
            self.nrf.decoder.push(&chunk, &mut frames);
        }
        for f in frames {
            log::debug!("rx frame id=0x{:02x} len={}", f.id, f.payload.len());
            if let Err(e) = self.handle_frame(f.id, &f.payload, bus, link) {
                log::warn!("rx frame id=0x{:02x} bus error: {e}", f.id);
            }
            // The fatal error is published mid-frame; nothing follows it.
            if self.lifecycle.fatal {
                return Ok(());
            }
        }
        self.forward_watched(bus, link)?;
        self.drain_bus_notifications(bus);
        // The command watcher and link supervisor run continuously alongside
        // the state watchers.
        self.drain_commands(bus, link)?;
        if self.poll_ota_range_requests(bus) {
            self.flush_outbound(link);
        }
        self.nrf
            .link
            .tick(self.lifecycle.now_ms, link, self.nrf.decoder.stats());
        if self.nrf.link.take_negotiation_complete() {
            // Every completed negotiation asks for the retained clock once.
            self.request_rtc(link);
            // The link is settled (fast or still at the boot rate): push every
            // mirrored field once now, instead of during the baud exchange.
            if self.nrf.link.take_needs_resync() {
                log::info!("link upshift: re-pushing cached state");
            }
            self.bridge.seen.clear();
            let _ = self.forward_watched(bus, link);
        }
        self.sync_link_status(bus);
        self.link_effects(bus, link);
        Ok(())
    }

    /// Advance the virtual clock and enforce the check-in deadline.
    pub fn advance_to(&mut self, now_ms: u64, bus: &mut Client, link: &mut dyn NrfLink) {
        // The service is parked on a fatal incompatibility: no keepalive, no
        // poller, no re-init. `shutdown` remains available to the run loop.
        if self.lifecycle.fatal {
            return;
        }
        self.lifecycle.now_ms = now_ms;
        self.nrf.link.tick(now_ms, link, self.nrf.decoder.stats());
        // A link write failure (including a keepalive PING) is not dropped:
        // the manager hands it over and it lands on the `ble`/1 surface.
        let link_error = self.nrf.link.take_link_error();
        self.sync_link_status(bus);
        match self.pump(bus, link) {
            Ok(()) => self.report_serial_fault(bus, link_error.as_deref()),
            Err(e) => {
                self.report_serial_fault(bus, Some(&e));
                // A dead link drops every bulk session and its inhibitor; the
                // next session starts from a clean association.
                self.release_bulk(bus, link);
            }
        }
        self.expire_rtc_request();
        self.poll_trusted_time(bus, link);
        self.poll_tunnel(bus, link);
        self.run_pending_flash(bus, link);
        self.link_effects(bus, link);
    }

    /// Raise `ble`/1 on a link failure and clear it once the link works again.
    /// A bus that cannot record the fault is logged: there is no other surface.
    fn report_serial_fault(&mut self, bus: &mut Client, error: Option<&str>) {
        match error {
            Some(e) => {
                if self.nrf.serial_fault {
                    return;
                }
                log::error!("serial link failure: {e}");
                match bus.fault_raise("ble", "1") {
                    Ok(_) => self.nrf.serial_fault = true,
                    Err(bus_err) => log::error!("raising ble/1 fault failed: {bus_err}"),
                }
            }
            None if self.nrf.serial_fault => match bus.fault_clear("ble", "1") {
                Ok(_) => {
                    self.nrf.serial_fault = false;
                    log::info!("nRF serial link recovered; ble/1 cleared");
                }
                Err(bus_err) => log::error!("clearing ble/1 fault failed: {bus_err}"),
            },
            None => {}
        }
    }

    /// Raise `ble`/2 with the first failed init frame and clear it once the
    /// sequence completes. A bus that cannot record the fault is logged.
    fn report_init_fault(&mut self, bus: &mut Client, error: Option<&str>) {
        match error {
            Some(e) => {
                if self.nrf.nrf_init_fault {
                    return;
                }
                match bus.fault_raise("ble", NRF_INIT_FAULT_CODE) {
                    Ok(_) => {
                        self.nrf.nrf_init_fault = true;
                        self.nrf.nrf_init_error = Some(e.to_string());
                    }
                    Err(bus_err) => log::error!("raising ble/2 fault failed: {bus_err}"),
                }
            }
            None if self.nrf.nrf_init_fault => match bus.fault_clear("ble", NRF_INIT_FAULT_CODE) {
                Ok(_) => {
                    self.nrf.nrf_init_fault = false;
                    self.nrf.nrf_init_error = None;
                    log::info!("nRF initialization recovered; ble/2 cleared");
                }
                Err(bus_err) => log::error!("clearing ble/2 fault failed: {bus_err}"),
            },
            None => {}
        }
    }

    /// `LINK_CAPS & 0x10` is the tunnel capability gate. A peer that answers CAPS
    /// without the bit is pre-tunnel firmware: flash the bundled baseline once
    /// and never open the tunnel before the bit is seen.
    fn tunnel_caps_gate(&mut self) {
        let caps = self.nrf.link.caps();
        if caps == 0 {
            // No CAPS answer yet; the gate can't run.
            return;
        }
        if caps & LINK_CAP_TUNNEL != 0 {
            self.phone.tunnel_ready = true;
            return;
        }
        self.phone.tunnel_ready = false;
        if self.phone.caps_gate_done || !self.lifecycle.cfg.auto_update {
            return;
        }
        self.phone.caps_gate_done = true;
        if dfu::find_latest_zip_pair(&self.lifecycle.cfg.firmware_dir).is_none() {
            log::warn!(
                "nRF lacks LINK_CAP_TUNNEL and no baseline bundle is installed; tunnel stays off"
            );
            return;
        }
        if self.update.pending_flash.is_none() {
            log::warn!("nRF lacks LINK_CAP_TUNNEL; flashing the bundled baseline");
            self.update.pending_flash = Some(PendingFlash::Force);
        }
    }

    /// Run the repair/re-push work the link manager asked for. A fallback
    /// re-initialises the nRF (it most likely rebooted) and renegotiates; an
    /// upshift reopens the port, so cached state is pushed again.
    fn link_effects(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.tunnel_caps_gate();
        if self.nrf.link.take_needs_reinit() {
            log::info!("link repair: re-initialising the nRF52");
            // The port was reopened: a session bound to the old association
            // cannot continue, so every bulk inhibitor is released.
            self.release_bulk(bus, link);
            if self.init_sequence(bus, link) {
                self.bridge.seen.clear();
                let _ = self.forward_watched(bus, link);
            }
            self.nrf.link.start_negotiation(self.lifecycle.now_ms, link);
        } else if self.nrf.link.take_needs_resync() {
            log::info!("link upshift: re-pushing cached state");
            self.bridge.seen.clear();
            let _ = self.forward_watched(bus, link);
            if self.phone.tunnel_ready && self.phone.sec == (0, 0, 0) {
                let _ = self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_SYNC, 1);
            }
        }
    }

    /// Publish `ble.link-baud` and `ble.link-caps` when either changes.
    fn sync_link_status(&mut self, bus: &mut Client) {
        let status = (self.nrf.link.current_baud(), self.nrf.link.caps());
        if status == self.nrf.link_status_seen {
            return;
        }
        log::info!("link status: baud={} caps=0x{:x}", status.0, status.1);
        self.nrf.link_status_seen = status;
        let _ = bus.state_push(
            StateKey::Ble,
            &[
                ("link-baud".to_string(), Val::Text(status.0.to_string())),
                ("link-caps".to_string(), Val::Text(status.1.to_string())),
            ],
        );
    }

    /// Publish the fatal status once, then park. Subsequent ticks are no-ops
    /// so the run loop still handles SIGTERM and exits cleanly.
    fn set_error_and_park(
        &mut self,
        bus: &mut Client,
        message: impl Into<String>,
    ) -> Result<(), String> {
        let message = message.into();
        log::error!("Fatal error: {message}");
        bus.state_push(
            StateKey::Ble,
            &[
                ("service-health".to_string(), Val::Text("error".to_string())),
                ("service-error".to_string(), Val::Text(message)),
            ],
        )?;
        self.lifecycle.fatal = true;
        Ok(())
    }

    /// The only place this service writes to a vehicle command queue. The
    /// origin latched in `handle_frame` travels with the verb so the consumer
    /// can authorize it. Non-vehicle queues keep plain `queue_send`.
    fn bus_command(&mut self, bus: &mut Client, queue: &str, verb: &[u8]) -> Result<(), String> {
        bus.queue_send_tagged(queue, self.lifecycle.frame_origin, verb)
            .map_err(|e| e.to_string())
    }

    fn version_mdb(&mut self, bus: &mut Client) -> Option<String> {
        let h = self.read_state(bus, StateKey::VersionMdb).ok()?;
        h.get("version")
            .or_else(|| h.get("version_id"))
            .map(|v| v.to_string())
            .filter(|v| !v.is_empty())
    }

    // -------------------------------------------------------------- commands

    /// Consume every queued `scooter:bluetooth` command.
    /// Each item is acknowledged by being popped before it is acted on; a write
    /// failure is returned to the run loop. Unknown commands are dropped
    /// without a write.
    pub fn drain_commands(
        &mut self,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if self.lifecycle.fatal {
            return Ok(());
        }
        let dirty = self
            .bridge
            .mirror
            .as_ref()
            .and_then(MirrorCache::take_dirty_queues);
        let should_drain = !self.bridge.q_bluetooth_initial_drained
            || dirty.as_ref().is_none_or(|q| q.contains(Q_BLUETOOTH));
        self.bridge.q_bluetooth_initial_drained = true;
        if !should_drain {
            return Ok(());
        }
        while let Ok(Some(payload)) = bus.queue_try_receive(Q_BLUETOOTH) {
            let command = String::from_utf8_lossy(&payload).trim().to_string();
            log::debug!("Bluetooth control command received");
            self.on_bluetooth_command(&command, link)?;
        }
        Ok(())
    }

    fn on_bluetooth_command(
        &mut self,
        command: &str,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if command == "firmware-update" {
            // The command force-flashes the newest shipped bundle; it never
            // compares the reported nRF version. The version-triggered check
            // has its own path and is untouched by this command.
            log::info!("force firmware update requested");
            self.update.pending_flash = Some(PendingFlash::Force);
            return Ok(());
        }
        if let Some(path) = command.strip_prefix("firmware-update-file:") {
            log::info!("serial DFU requested for {path}");
            self.update.pending_flash = Some(PendingFlash::File(PathBuf::from(path)));
            return Ok(());
        }
        let Some((msg_type, subtype, value)) = bluetooth_command_frame(command) else {
            return Ok(());
        };
        self.w_u16(link, msg_type, subtype, value)
    }
}

fn share_error_text(error: ShareError) -> String {
    if error == ShareError::INVALID {
        "invalid request".to_string()
    } else if error == ShareError::NO_SPACE {
        "grant limit reached".to_string()
    } else if error == ShareError::NOT_FOUND {
        "grant not found".to_string()
    } else if error == ShareError::EXPIRED {
        "grant expired".to_string()
    } else if error == ShareError::DENIED {
        "denied".to_string()
    } else {
        "storage error".to_string()
    }
}

fn grant_json(grant: &Grant) -> String {
    format!(
        r#"{{"id":"{}","label":{},"scope":{},"created_at":{},"expires_at":{},"revoked":{}}}"#,
        grant.id_hex(),
        serde_json::Value::String(grant.label.clone()),
        grant.scope,
        grant.created_at,
        grant.expires_at,
        grant.revoked
    )
}

fn base64url_nopad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let bits = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((bits >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((bits >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((bits >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(bits & 0x3f) as usize] as char);
        }
    }
    out
}

fn grant_code(grant: &Grant) -> String {
    format!(
        "scootie-access:1:{}:{}:{}:{}",
        base64url_nopad(&grant.id[..]),
        base64url_nopad(&grant.secret[..]),
        grant.expires_at,
        base64url_nopad(grant.label.as_bytes())
    )
}

/// Draw a host-session nonce. `entropy` is the four bytes the random source
/// returned (`None` when it is unavailable); `nanos` is the clock reading the
/// fallback maps into the positive 31-bit range.
///
/// Exposed so the fallback is exercised deterministically: a test passes
/// `None` instead of arranging a broken `/dev/urandom`.
#[doc(hidden)]
pub fn host_session_nonce_from(entropy: Option<[u8; 4]>, nanos: u128) -> i32 {
    if let Some(raw) = entropy {
        let nonce = (u32::from_le_bytes(raw) & 0x7fff_ffff) as i32;
        if nonce != 0 {
            return nonce;
        }
    }
    (nanos % 0x7fff_fffe) as i32 + 1
}

fn new_host_session_nonce() -> i32 {
    use std::io::Read;
    let mut raw = [0u8; 4];
    let entropy = std::fs::File::open("/dev/urandom")
        .ok()
        .and_then(|mut f| f.read_exact(&mut raw).ok().map(|_| raw));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    host_session_nonce_from(entropy, nanos)
}

/// The `scooter:bluetooth` command vocabulary:
/// command → `(message type, relative sub-type, value)`. `remove` uses the
/// PIN-remove type (0xA080+3) with relative sub-type 0 and value 1.
fn bluetooth_command_frame(command: &str) -> Option<(u16, u16, u16)> {
    Some(match command {
        "advertising-start-with-whitelisting" => (T_BLE_COMMAND, CMD_ADV_START_WITH_WHITELIST, 0),
        "advertising-restart-no-whitelisting" => (T_BLE_COMMAND, CMD_ADV_RESTART_NO_WHITELIST, 0),
        "advertising-stop" => (T_BLE_COMMAND, CMD_ADV_STOP, 0),
        "delete-bond" => (T_BLE_COMMAND, CMD_DELETE_BOND, 0),
        "delete-all-bonds" => (T_BLE_COMMAND, CMD_DELETE_ALL_BONDS, 0),
        "remove" => (T_BLE_PARAM + S_BLE_PIN_REMOVE, 0, 1),
        "ltc-enable" => (T_LTC_CONTROL, S_LTC_SET, 1),
        "ltc-disable" => (T_LTC_CONTROL, S_LTC_SET, 0),
        "ltc-force-enable" => (T_LTC_CONTROL, S_LTC_FORCE_SET, 1),
        "ltc-force-disable" => (T_LTC_CONTROL, S_LTC_FORCE_SET, 0),
        "ltc-status" => (T_LTC_CONTROL, S_LTC_STATUS, 0),
        "data-stream-sync" => (T_DATA_STREAM, S_DATA_STREAM_SYNC, 1),
        _ => return None,
    })
}
