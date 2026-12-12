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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Inbound as BusInbound, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

use crate::ble_cbor;
use crate::bulk::{self, Bulk, Ota};
use crate::cbor::{self, Value};
use crate::consts::*;
use crate::dfu::{self, DfuPlan, FirmwareVersion};
use crate::firmware_update::{
    Clock as FwClock, DfuBus, FirmwareUpdateConfig, FirmwareUpdater, InhibitRecord, LinkControl,
    ProcessRunner, Runner,
};
use crate::link::{LinkManager, NrfLink};
use crate::mux::{self, Inbound, LinkFrame, Mux, Session};
use crate::ota;
use crate::ota::dbc_handoff::Handoff;
use crate::ota::handoff::{Installer, QueueInstaller};
use crate::ota::INHIBITOR_ID;
use crate::rpc;
use crate::shares::GrantStore;
use crate::telemetry::Telemetry;
use crate::usock::{self, Decoder};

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
        }
    }
}

/// The service refused to come up. The binary exits FATAL on this — in
/// particular it never opens the UART (BLE-02).
#[derive(Debug)]
pub struct StartError(pub String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The watched keys and the fields forwarded to the nRF. `system.mdb-version`
/// only: `system.nrf-fw-version` is what the nRF itself reported, and echoing it
/// back would be a frame loop.
const WATCH: &[(StateKey, &[&str])] = &[
    (
        StateKey::Vehicle,
        &["state", "seatbox:lock", "handlebar:lock-sensor"],
    ),
    (StateKey::EngineEcu, &["odometer"]),
    (StateKey::System, &["mdb-version"]),
    (
        StateKey::Battery0,
        &["state", "present", "charge", "cycle-count"],
    ),
    (
        StateKey::Battery1,
        &["state", "present", "charge", "cycle-count"],
    ),
    (
        StateKey::PowerManager,
        &["state", "wakeup-seq", "wake-timer-seconds"],
    ),
    (StateKey::Navigation, &["destination"]),
    // `tap` makes every physical authentication distinct, so a repeat tap
    // re-arms the pairing window while a re-sent identical hash does not.
    (StateKey::Keycard, &["command-result", "authentication", "tap"]),
    (StateKey::Alarm, &["status", "trigger:source"]),
    (StateKey::Ble, &["pin-code"]),
];

/// Private sentinel topic that ends one telemetry notification drain.
const NOTIFY_PROBE_TOPIC: &str = "ble:notify-probe";

/// Fault code 2 in group `ble`: the nRF52 init sequence is incomplete.
const NRF_INIT_FAULT_CODE: &str = "2";

/// Fault group for the control-board pack: `alert:N` and `fault:N` codes keep
/// the two wire slots apart in one broker set.
const CB_BATTERY_FAULT_GROUP: &str = "cb-battery";

/// Poll cadence for `scooter:ota:<component>:req` while a BLE range session is open.
const OTA_RANGE_POLL_INTERVAL_MS: u64 = 20;

/// `power:inhibits` prefixes owned exclusively by `scootie-bluetooth`.
const OWNED_INHIBITOR_PREFIXES: &[&str] = &[
    "ble-files",
    INHIBITOR_ID,
    crate::firmware_update::INHIBIT_ID,
];

type ClockSetter = Box<dyn FnMut(i64) -> Result<(), String>>;
type BootloaderProbe = Box<dyn FnMut(&mut dyn NrfLink) -> Result<u32, String>>;

pub struct Service {
    cfg: Config,
    now_ms: u64,
    /// When the nRF turned the rails on; `None` = the service's own start.
    boot_ms: Option<u64>,
    started: bool,
    checkin_sent_at: Option<u64>,
    decoder: Decoder,
    /// Last forwarded `(value, write generation)` per watched field. Keying on
    /// the generation too means two identical back-to-back writes are both
    /// forwarded instead of the second being swallowed as a duplicate.
    seen: BTreeMap<String, (String, u64)>,
    /// Last nRF reset resync; the firmware re-sends RESET_INFO every 10 s until
    /// ACKed, so re-initialise at most once per `RESET_RESYNC_DEBOUNCE_MS`.
    last_resync_ms: Option<u64>,
    plan: Option<DfuPlan>,
    /// The negotiated USOCK link.
    link: LinkManager,
    /// Last `ble.link-baud`/`link-caps` published, so only changes hit the bus.
    link_status_seen: (u32, u32),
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
    /// Active `cb-battery` alert code, so a superseded alert is cleared.
    cb_alert: Option<&'static str>,
    /// Active `cb-battery` protection/battery fault code.
    cb_fault: Option<&'static str>,
    /// Pending retained-clock request: token and the reply deadline.
    rtc_pending: Option<u64>,
    rtc_deadline_ms: u64,
    /// Incremented by every request and by re-init, so a request whose write
    /// failed or whose reply belongs to a previous session is never accepted.
    rtc_generation: u64,
    /// A nonce forced by a test; production draws a random token.
    rtc_token: Option<u64>,
    /// The wall clock, injectable so plausibility is testable.
    epoch_source: Box<dyn Fn() -> i64>,
    /// NTP trust probe (`chronyc tracking` on target), injectable in tests so
    /// host `chronyd` state never leaks into virtual-clock tests.
    ntp_probe: Box<dyn FnMut() -> bool>,
    /// How the wall clock is moved; unprivileged tests record instead.
    clock_setter: Option<ClockSetter>,
    /// Last GPS confirmation and NTP trust seen by the trusted-time monitor.
    last_gps_sync: Option<String>,
    last_ntp_trusted: bool,
    /// Virtual-clock timestamp of the most recent NTP-driven nRF RTC seed,
    /// used to periodically refresh the nRF clock against 32.768 kHz drift.
    last_ntp_seed_ms: Option<u64>,
    /// When the trusted-time monitor next samples its sources.
    trusted_time_next_ms: Option<u64>,
    /// Persistent synthetic clock stamp updated on trusted time sync.
    hwclock_stamp: PathBuf,
    /// A phone LTC command is on the wire, so the nRF's answer is its reply.
    ltc_pending: bool,
    /// Last LTC4020 answer the nRF reported; `system.ltc` returns it.
    ltc_status: String,
    /// The BLE tunnel mux: fragments, windows, credits, LINK frames.
    mux: Mux,
    /// The current phone session (path, role, scopes, MTU).
    session: Session,
    /// TELEM registry, subscriptions and emission.
    telemetry: Telemetry,
    /// BULK file sessions.
    bulk: Bulk,
    /// The OTA adapter over the existing receiver.
    ota_tunnel: Ota,
    /// Share grants.
    shares: GrantStore,
    /// The connection's `SEC_CHANGED` (sm, lv, bonded); ownership comes from
    /// here, never from `CONNECTED`.
    sec: (u8, u8, u8),
    /// The caps gate ran once; a peer without LINK_CAP_TUNNEL is not retried
    /// every tick.
    caps_gate_done: bool,
    /// `ble-files` is currently in `power:inhibits` for a live BULK session.
    bulk_inhibited: bool,
    /// A `system.dbc_power` wait is polling the dashboard state.
    dbc_wait: Option<DbcWait>,
    /// One outstanding keycard command, awaiting `Keycard.command-result`.
    keycard_wait: Option<KeycardWait>,
    /// The telemetry drain's sentinel topic is subscribed, and its sequence.
    notify_probe_ready: bool,
    notify_probe_seq: u64,
    /// `LINK_CAPS & 0x10` was seen: the tunnel may carry traffic.
    tunnel_ready: bool,
    /// The DBC bundle handoff: lock claim, heartbeat and transfer worker.
    dbc_handoff: Handoff,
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
    /// A fatal incompatibility was published: every later tick is a no-op, so
    /// the process cannot restart the init loop while the supervisor can still
    /// stop it.
    fatal: bool,
    /// Who the frame currently being dispatched came from. Set and cleared in
    /// exactly one place, [`Service::handle_frame`] (D5).
    frame_origin: Origin,
    /// The `Keycard.tap` value that last armed the bootstrap window, so a
    /// poller re-sending an unchanged hash does not re-arm it.
    keycard_armed_tap: Option<String>,
    /// Highest `power-manager:wakeup-seq` processed for post-wake recovery.
    last_wakeup_seq: u64,
    /// True once the data stream or fast link was torn down for suspend or
    /// hibernation, so the next `"running"` state re-enables the stream and
    /// renegotiates. False at boot and after recovery completes, preventing
    /// resyncs (`self.seen.clear()`) from re-entering post-wake recovery in a
    /// loop when `wakeup-seq` is absent.
    needs_wake_recovery: bool,
    /// The `wakeup-seq` value whose post-wake stream/link recovery already ran,
    /// preventing duplicate recovery when `"running"` is also observed for the
    /// same wake. Cleared on `"suspending"` / `"suspending-imminent"`.
    wake_recovered_seq: Option<u64>,
}

/// A serialized keycard command awaiting the driver's state change.
struct KeycardWait {
    req_id: u32,
    deadline_ms: u64,
    /// `command-result` generation at send time.
    generation: u64,
    /// For a phone removal, the fingerprint the driver must actually drop.
    phone: Option<String>,
}

/// A deferred `system.dbc_power` `on-wait`/`off-wait`: the response is sent
/// when the dashboard reports the requested state or the 60 s deadline passes.
struct DbcWait {
    req_id: u32,
    on: bool,
    deadline_ms: u64,
    next_poll_ms: u64,
}

/// Which updater entry point the next tick runs.
enum PendingFlash {
    /// The version-triggered check compares the nRF's version against the zip.
    Version(String),
    /// The `firmware-update` command flashes the newest zip unconditionally.
    Force,
    /// A zip streamed over the BLE OTA channel (`ota.start{component:"nrf"}`).
    File(PathBuf),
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
        Service {
            cfg,
            now_ms: 0,
            boot_ms: None,
            started: false,
            checkin_sent_at: None,
            decoder: Decoder::new(),
            seen: BTreeMap::new(),
            last_resync_ms: None,
            plan: None,
            link: LinkManager::new(),
            link_status_seen: (LINK_BAUD_DEFAULT, 0),
            host_nonce: None,
            pending_host_nonce: None,
            host_session_deadline_ms: 0,
            host_capabilities: 0,
            serial_fault: false,
            nrf_init_fault: false,
            nrf_init_error: None,
            cb_alert: None,
            cb_fault: None,
            rtc_pending: None,
            rtc_deadline_ms: 0,
            rtc_generation: 0,
            rtc_token: None,
            epoch_source: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            }),
            ntp_probe: Box::new(ntp_trusted),
            clock_setter: None,
            last_gps_sync: None,
            last_ntp_trusted: false,
            last_ntp_seed_ms: None,
            trusted_time_next_ms: None,
            hwclock_stamp: PathBuf::from(DEFAULT_HWCLOCK_STAMP),
            ltc_pending: false,
            ltc_status: "unknown".to_string(),
            mux: Mux::new(),
            session: Session::new(PATH_OWNER, crate::shares::scooter_id(), 23),
            telemetry: Telemetry::new().expect("the compiled-in telemetry registry"),
            bulk,
            ota_tunnel,
            shares: GrantStore::load(grants_file, 0).unwrap_or_else(|e| {
                log::error!("grants store unavailable: {e}");
                GrantStore::load("/nonexistent/grants.json", 0)
                    .expect("an empty grants store is always constructible")
            }),
            sec: (0, 0, 0),
            caps_gate_done: false,
            bulk_inhibited: false,
            dbc_wait: None,
            keycard_wait: None,
            notify_probe_ready: false,
            notify_probe_seq: 1,
            tunnel_ready: false,
            dbc_handoff: Handoff::new(),
            ota_seen: BTreeMap::new(),
            firmware,
            fw_runner: Box::new(ProcessRunner),
            fw_real_sleeps: true,
            bootloader_probe: None,
            pending_flash: None,
            fatal: false,
            frame_origin: Origin::Local,
            keycard_armed_tap: None,
            last_wakeup_seq: 0,
            needs_wake_recovery: false,
            wake_recovered_seq: None,
        }
    }

    /// Force the host-session nonce (the harness scripts the nRF's ACK).
    pub fn set_host_session_nonce(&mut self, nonce: i32) {
        self.host_nonce = Some(nonce);
    }

    /// Force the retained-clock request token (a test scripts the reply).
    #[doc(hidden)]
    pub fn set_rtc_token(&mut self, token: u64) {
        self.rtc_token = Some(token);
    }

    /// Replace the wall clock read (plausibility and "already current" checks).
    #[doc(hidden)]
    pub fn set_epoch_source(&mut self, source: impl Fn() -> i64 + 'static) {
        self.epoch_source = Box::new(source);
    }

    /// Replace the system-clock write; unprivileged tests record the calls.
    #[doc(hidden)]
    pub fn set_clock_setter(&mut self, setter: impl FnMut(i64) -> Result<(), String> + 'static) {
        self.clock_setter = Some(Box::new(setter));
    }

    /// Override the on-disk synthetic clock stamp path (default `/data/scootie/hwclock`).
    #[doc(hidden)]
    pub fn set_hwclock_stamp(&mut self, path: impl Into<PathBuf>) {
        self.hwclock_stamp = path.into();
    }

    /// Test seam: drive link-manager edges the run loop cannot reach directly.
    #[doc(hidden)]
    pub fn link_manager_mut(&mut self) -> &mut LinkManager {
        &mut self.link
    }

    /// `invalidateNRFTimeRequest`: discard any request from a previous UART
    /// session before a new init sequence starts.
    fn invalidate_rtc_request(&mut self) {
        self.rtc_generation = self.rtc_generation.wrapping_add(1);
        self.rtc_pending = None;
        self.rtc_deadline_ms = 0;
        self.rtc_token = None;
    }

    /// Ask the nRF for its retained clock: one map carrying the valueless get
    /// key and a fresh random token.
    pub fn request_rtc(&mut self, link: &mut dyn NrfLink) {
        self.rtc_generation = self.rtc_generation.wrapping_add(1);
        let generation = self.rtc_generation;
        let token = self.rtc_token.unwrap_or_else(new_rtc_token);
        self.rtc_pending = Some(token);
        self.rtc_deadline_ms = self.now_ms + RTC_RESPONSE_WINDOW_MS;
        let payload = cbor::encode_entries(
            T_RTC,
            &[(S_RTC_GET, Value::Null), (S_RTC_TOKEN, Value::U64(token))],
        );
        let sent = usock::try_encode_frame(T_RTC as u8, &payload)
            .map_err(|e| e.to_string())
            .and_then(|frame| link.write(&frame).map_err(|e| e.to_string()));
        if let Err(e) = sent {
            // A newer request (or a re-init) owns the state now.
            if self.rtc_generation == generation {
                self.rtc_pending = None;
            }
            log::warn!("retained-clock request failed: {e}");
        }
    }

    /// The response window elapsed: drop the pending request.
    pub fn expire_rtc_request(&mut self) {
        if self.rtc_pending.is_some() && self.now_ms >= self.rtc_deadline_ms {
            self.rtc_pending = None;
            log::info!("retained clock unavailable: no response");
        }
    }

    /// Copy a trusted wall clock to the retained clock and advance the on-disk
    /// synthetic clock stamp. Rejected when the clock is implausible, so a
    /// bogus reading never reaches the nRF or `/data/scootie/hwclock`.
    pub fn seed_trusted_clock(&mut self, epoch: i64, source: &str, link: &mut dyn NrfLink) -> bool {
        if !self.rtc_plausible(epoch) {
            log::warn!("retained-clock seed rejected: clock is implausible");
            return false;
        }
        if let Err(e) = self.w_u64_epoch(link, T_RTC, S_RTC_SET, epoch) {
            log::warn!("retained-clock seed failed: {e}");
            return false;
        }
        self.persist_hwclock(epoch);
        log::info!("seeded the retained clock from {source}: {epoch}");
        true
    }

    /// Seed on a new GPS confirmation, on an NTP trust transition, or
    /// periodically (`TRUSTED_TIME_RESEED_MS`) while NTP remains trusted so
    /// 32.768 kHz crystal drift in the nRF is bounded on long uptimes.
    pub fn sync_trusted_time(
        &mut self,
        gps_sync: Option<&str>,
        ntp_trusted: bool,
        link: &mut dyn NrfLink,
    ) {
        if let Some(sync) = gps_sync.filter(|s| !s.is_empty()) {
            if self.last_gps_sync.as_deref() != Some(sync) {
                if self.seed_trusted_clock((self.epoch_source)(), "GPS-confirmed clock", link) {
                    self.last_gps_sync = Some(sync.to_string());
                }
                self.last_ntp_trusted = ntp_trusted;
                if ntp_trusted {
                    self.last_ntp_seed_ms = Some(self.now_ms);
                } else {
                    self.last_ntp_seed_ms = None;
                }
                return;
            }
        }
        if ntp_trusted {
            let reseed_due = !self.last_ntp_trusted
                || self.last_ntp_seed_ms.is_none_or(|last| {
                    self.now_ms.saturating_sub(last) >= TRUSTED_TIME_RESEED_MS
                });
            if reseed_due {
                let seeded =
                    self.seed_trusted_clock((self.epoch_source)(), "NTP-confirmed clock", link);
                self.last_ntp_trusted = seeded;
                if seeded {
                    self.last_ntp_seed_ms = Some(self.now_ms);
                }
                return;
            }
        } else {
            self.last_ntp_seed_ms = None;
        }
        self.last_ntp_trusted = ntp_trusted;
    }

    /// An explicit phone-supplied timestamp: set the system clock, then seed
    /// the retained clock from the same value.
    pub fn set_system_time(
        &mut self,
        timestamp: &str,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        self.set_system_time_epoch(timestamp, link).map(|_| ())
    }

    fn set_system_time_epoch(
        &mut self,
        timestamp: &str,
        link: &mut dyn NrfLink,
    ) -> Result<(i64, bool), String> {
        let trimmed = timestamp.trim();
        let epoch = trimmed.parse::<i64>().map_err(|e| {
            // The reply quotes the integer parse error verbatim.
            let reason = match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    "value out of range"
                }
                _ => "invalid syntax",
            };
            format!("invalid timestamp: strconv.ParseInt: parsing {trimmed:?}: {reason}")
        })?;
        self.set_clock(epoch)?;
        let seeded = self.seed_trusted_clock(epoch, "explicit Bluetooth time", link);
        Ok((epoch, seeded))
    }

    /// Advance the on-disk synthetic clock stamp (`/data/scootie/hwclock`) so
    /// even a sudden power loss + CB battery pull keeps a recent floor.
    fn persist_hwclock(&self, epoch: i64) {
        if let Err(e) = persist_hwclock_stamp(&self.hwclock_stamp, epoch) {
            log::warn!(
                "updating hwclock stamp {} failed: {e}",
                self.hwclock_stamp.display()
            );
        }
    }

    fn publish_clock_sync(bus: &mut Client, source: &str, epoch: i64) {
        let stamp = crate::calendar::format_rfc3339_utc(epoch);
        let fields = [
            ("source".to_string(), Val::Text(source.to_string())),
            ("synced-at".to_string(), Val::Text(stamp.clone())),
            ("updated".to_string(), Val::Text(stamp)),
        ];
        if let Err(e) = bus.state_push(StateKey::Clock, &fields) {
            log::warn!("clock sync publish ({source}) failed: {e}");
        }
    }

    /// Host capabilities negotiated by the init handshake; bit 0 is external
    /// temperature streaming.
    pub fn host_capabilities(&self) -> i32 {
        self.host_capabilities
    }

    /// The first init-frame failure of the last sequence, while `ble`/2 is up.
    pub fn init_fault(&self) -> Option<&str> {
        self.nrf_init_error.as_deref()
    }

    /// The negotiated link state (`CurrentBaud`/`Caps`).
    pub fn link_manager(&self) -> &LinkManager {
        &self.link
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// The nRF's rails came up at `ms` — the 2-minute boot-up timer starts here.
    pub fn set_boot_ms(&mut self, ms: u64) {
        self.boot_ms = Some(ms);
    }

    /// `start_at + 120 s`: the moment the nRF52 power-cycles the board if it has
    /// not seen a `VERSION` request (BLE-02).
    pub fn checkin_deadline_ms(&self) -> u64 {
        self.boot_ms.unwrap_or(self.now_ms) + CHECKIN_DEADLINE_MS
    }

    pub fn checkin_sent(&self) -> bool {
        self.checkin_sent_at.is_some()
    }

    /// Earliest armed deadline (link negotiation/keepalive, check-in, retained
    /// clock reply, DBC wait poll, trusted-time sample). The service also polls
    /// the bus every pass, bounded by the bin's idle cap.
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.link.next_deadline(),
            self.trusted_time_next_ms,
            self.rtc_pending.map(|_| self.rtc_deadline_ms),
            self.dbc_wait.as_ref().map(|w| w.next_poll_ms),
            self.mux.next_deadline(),
            self.telemetry.next_deadline(),
            (self.started && !self.checkin_sent()).then_some(self.checkin_deadline_ms()),
            self.ota_tunnel
                .receiver
                .range_session()
                .map(|_| self.now_ms.saturating_add(OTA_RANGE_POLL_INTERVAL_MS)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn dfu_plan(&self) -> Option<&DfuPlan> {
        self.plan.as_ref()
    }

    /// `Bootstrap`/`startNormally`: the bus first, then the UART, then the init
    /// sequence (which carries the check-in) and the initial state push.
    pub fn start(
        &mut self,
        now_ms: u64,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), StartError> {
        self.now_ms = now_ms;
        self.started = true;

        // BLE-02: reach the datastore BEFORE opening the UART. The old service
        // exits FATAL here, and so does this one; the UART stays shut, which is
        // exactly why the board power-cycles without a datastore.
        if let Err(e) = bus.status() {
            return Err(StartError(format!(
                "datastore/bus unreachable before opening the UART: {e}"
            )));
        }

        // Clear any `ble-files`/`ble-ota`/`ble-dfu` inhibitors orphaned by a
        // previous crash before opening the UART or running DFU recovery.
        clear_owned_inhibitors(bus);
        // Seed the monotonic wake counter from the bus so a restart after prior
        // wakes does not spuriously double-trigger post-wake recovery; the first
        // wake on a fresh boot (absent -> "1") still triggers recovery.
        self.last_wakeup_seq = bus
            .state_get(StateKey::PowerManager)
            .ok()
            .and_then(|hash| wakeup_seq_from_hash(&hash))
            .unwrap_or(0);
        self.needs_wake_recovery = false;
        self.wake_recovered_seq = None;

        log::info!("bus ready; opening the USOCK link");
        link.open()
            .map_err(|e| StartError(format!("opening the nRF52 USOCK port: {e}")))?;

        // Bootstrap recovery: a bootloader answering the SLIP probe means the
        // application is not running. Probe before any USOCK frame — a
        // bootloader cannot answer one, and application replies would corrupt
        // the SLIP read. A failed or absent probe is the normal case.
        let probe_timeout = self.firmware.config().probe_timeout_ms;
        let probe = match self.bootloader_probe.as_mut() {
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
        // `startNormally` re-initialises and then starts the baud negotiation.
        self.link.start_negotiation(self.now_ms, link);
        // `StartTrustedTimeMonitor` waits 5 s after bootstrap, then polls.
        self.trusted_time_next_ms = Some(self.now_ms + TRUSTED_TIME_INITIAL_DELAY_MS);
        Ok(())
    }

    /// Graceful shutdown (`ShutdownNRF52`): stop accepting work, disable the
    /// nRF's data stream, then leave the port at the 115200 boot baud so an s6
    /// restart initialises a quiet, retuned link instead of writing 115200 into
    /// a 1 Mbaud peer. The BAUD_SET stays behind the stream-disable frame by
    /// one 50 ms pace; the local reopen itself writes nothing. Idempotent: a
    /// stopped link is already silent.
    pub fn shutdown(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        // `Stop`: a pending `dbc:*-wait` is cancelled with the service, and
        // every live bulk session releases its inhibitor instead of leaking it.
        self.release_bulk(bus, link);
        if self.link.stopped() {
            return;
        }
        self.link.stop();
        if self
            .w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)
            .is_ok()
        {
            // Keep BAUD_SET behind the stream-disable frame.
            link.pace(INIT_FRAME_SPACING_MS);
        }
        if self.link.current_baud() != LINK_BAUD_DEFAULT {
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
            self.link.downshift_for_suspend(link);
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
        let nonce = self.host_nonce.unwrap_or_else(new_host_session_nonce);
        self.host_capabilities = 0;
        self.pending_host_nonce = Some(nonce);
        self.host_session_deadline_ms = self.now_ms + HOST_SESSION_ACK_TIMEOUT_MS;
        let host_session = self.w_host_session(link, nonce);
        if host_session.is_ok() {
            self.checkin_sent_at = Some(self.now_ms);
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
        self.now_ms += INIT_FRAME_SPACING_MS;
    }

    /// Drain the link and forward bus state. Called by the run loop.
    pub fn pump(&mut self, bus: &mut Client, link: &mut dyn NrfLink) -> Result<(), String> {
        if self.fatal {
            return Ok(());
        }
        let mut frames = Vec::new();
        while let Some(chunk) = link.read().map_err(|e| e.to_string())? {
            if chunk.is_empty() {
                break;
            }
            self.decoder.push(&chunk, &mut frames);
        }
        for f in frames {
            log::debug!("rx frame id=0x{:02x} len={}", f.id, f.payload.len());
            self.handle_frame(f.id, &f.payload, bus, link)?;
            // The fatal error is published mid-frame; nothing follows it.
            if self.fatal {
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
        self.link.tick(self.now_ms, link, self.decoder.stats());
        if self.link.take_negotiation_complete() {
            // Every completed negotiation asks for the retained clock once.
            self.request_rtc(link);
            // The link is settled (fast or still at the boot rate): push every
            // mirrored field once now, instead of during the baud exchange.
            if self.link.take_needs_resync() {
                log::info!("link upshift: re-pushing cached state");
            }
            self.seen.clear();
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
        if self.fatal {
            return;
        }
        self.now_ms = now_ms;
        self.link.tick(now_ms, link, self.decoder.stats());
        // A link write failure (including a keepalive PING) is not dropped:
        // the manager hands it over and it lands on the `ble`/1 surface.
        let link_error = self.link.take_link_error();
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

    /// Feed the bus's `StateDelta` notifications into telemetry.
    ///
    /// `Client::read` blocks (and marks the connection failed) when nothing is
    /// buffered, so the drain needs an end marker: one sentinel publish on a
    /// private topic flushes every notification the broker queued before it,
    /// and reading stops at the sentinel. No idle read is ever attempted.
    ///
    /// Note: one extra broker round-trip per pass, because the bus client
    /// exposes no non-blocking peek. Upgrade path: a `Client::try_notification`
    /// would drop the sentinel entirely.
    fn drain_bus_notifications(&mut self, bus: &mut Client) {
        if !self.session.has_scope(SCOPE_VIEW) || self.telemetry.subscription().is_empty() {
            return;
        }
        if !self.notify_probe_ready {
            if bus.topic_subscribe(NOTIFY_PROBE_TOPIC, 0).is_err() {
                return;
            }
            self.notify_probe_ready = true;
        }
        let token = self.notify_probe_seq.to_string();
        self.notify_probe_seq = self.notify_probe_seq.wrapping_add(1);
        if bus
            .topic_publish(NOTIFY_PROBE_TOPIC, token.as_bytes(), 1)
            .is_err()
        {
            return;
        }
        loop {
            match bus.read() {
                Ok(BusInbound::Notification(Notification::StateDelta { key, changed })) => {
                    self.telemetry.on_state_delta(key, &changed);
                }
                Ok(BusInbound::Notification(Notification::TopicEntry {
                    topic, payload, ..
                })) if topic == NOTIFY_PROBE_TOPIC => {
                    if payload == token.as_bytes() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    /// Drive the tunnel: mux retransmits, the TELEM tick, OTA deadlines and
    /// the `ble-files` inhibitor. Fragments the mux produced go out as `0xB7`.
    fn poll_tunnel(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.drain_bus_notifications(bus);
        self.dbc_handoff.poll(bus, self.now_ms);
        let now = self.now_ms;
        {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mux: &mut self.mux,
                dbc: &mut self.dbc_handoff,
                now_ms: now,
                bulk_busy: self.bulk.busy(),
            };
            self.ota_tunnel.poll(now, &mut host);
            let mut events = self.mux.tick(now);
            for event in events.drain(..) {
                if matches!(event, Inbound::Timeout { .. } | Inbound::Silence) {
                    log::warn!("tunnel session ended by {event:?}");
                    self.session.reset();
                    self.telemetry.reset();
                    self.bulk.disconnect();
                }
            }
        }
        // TELEM rides its own tick; only authenticated sessions with SCOPE_VIEW receive telemetry.
        if self.session.has_scope(SCOPE_VIEW) {
            let payloads = self
                .telemetry
                .tick(now, self.session.max_fragment());
            for payload in payloads {
                self.mux.send_telem(&payload);
            }
        }
        self.poll_keycard(bus);
        self.poll_dbc_response(bus);
        self.pump_bulk_reads();
        self.apply_bulk_inhibitor(bus);
        self.poll_ota_install_fields(bus);
        self.poll_ota_range_requests(bus);
        self.flush_outbound(link);
    }

    /// Stream pending `files.open_read` chunks over `CH_BULK`, keeping at most
    /// two messages queued in the mux (one transmitting, one ahead) so
    /// fragment credits bound the pipeline without overflowing the backlog.
    fn pump_bulk_reads(&mut self) {
        if !self.tunnel_ready {
            return;
        }
        while let Some(session) = self.bulk.active_read_session() {
            // Always reap an already-finished read session even when CH_BULK
            // is at its in-flight cap; otherwise wait for peer ACKs.
            if self.mux.queued(CH_BULK) >= 2 && !self.bulk.read_at_eof(session) {
                break;
            }
            match self.bulk.read_chunk(session) {
                Ok(Some((offset, data))) => {
                    let frame = bulk::encode_data_frame(session, offset, &data);
                    if let Err(e) = self.mux.send(CH_BULK, &frame) {
                        log::warn!("queueing BULK read chunk failed: {e}");
                        let _ = self.bulk.abort(session);
                        break;
                    }
                }
                Ok(None) => {
                    // EOF: `read_chunk` already closed the read session.
                }
                Err(code) => {
                    log::warn!("reading BULK session {session} failed: error {code}");
                    let _ = self.bulk.abort(session);
                }
            }
        }
    }

    /// Write every queued fragment as one `0xB7` USOCK frame.
    fn flush_outbound(&mut self, link: &mut dyn NrfLink) {
        if !self.tunnel_ready {
            return;
        }
        self.mux.flush(self.now_ms);
        for fragment in self.mux.take_outbound() {
            let mut payload = Vec::with_capacity(1 + fragment.len());
            payload.push(self.session.path);
            payload.extend_from_slice(&fragment);
            if let Ok(frame) = usock::try_encode_frame(T_BLE_TUNNEL_OUT, &payload) {
                if let Err(e) = link.write(&frame) {
                    log::warn!("writing a tunnel frame failed: {e}");
                }
            }
        }
    }

    fn apply_bulk_inhibitor(&mut self, bus: &mut Client) {
        let active = self.bulk.busy();
        if active == self.bulk_inhibited {
            return;
        }
        let result = if active {
            bus.set_add("power:inhibits", "ble-files")
        } else {
            bus.set_remove("power:inhibits", "ble-files")
        };
        match result {
            Ok(_) => self.bulk_inhibited = active,
            Err(e) => log::warn!("ble-files inhibitor update failed: {e}"),
        }
    }

    /// Capture the pre-install `ota` hash baseline right before handing a
    /// completed bundle to `update-service`, so the next `poll_ota_install_fields`
    /// tick does not mistake stale pre-install `idle`/`error`/`pending-reboot`
    /// values for an outcome of the install that was just queued.
    fn snapshot_ota_seen(&mut self, bus: &mut Client) {
        self.ota_seen.clear();
        let Ok(hash) = bus.state_get(StateKey::Ota) else {
            return;
        };
        for component in ["mdb", "dbc"] {
            for field in [
                format!("install-progress:{component}"),
                format!("status:{component}"),
                format!("error-message:{component}"),
                format!("update-version:{component}"),
            ] {
                if let Some(value) = hash.get(&field) {
                    self.ota_seen
                        .insert(format!("ota.{field}"), value.to_string());
                }
            }
        }
    }

    /// Relay update-service's install progress (`ota` hash) to the phone.
    fn poll_ota_install_fields(&mut self, bus: &mut Client) {
        let receiver = &self.ota_tunnel.receiver;
        if receiver.state() != ota::State::Installing && !receiver.waiting_outcome() {
            self.ota_seen.clear();
            return;
        }
        let Ok(hash) = bus.state_get(StateKey::Ota) else {
            return;
        };
        let mut changes = Vec::new();
        for component in ["mdb", "dbc"] {
            let mut meta_changed = false;
            for meta in [
                format!("error-message:{component}"),
                format!("update-version:{component}"),
            ] {
                if let Some(value) = hash.get(&meta) {
                    let value = value.to_string();
                    let slot = format!("ota.{meta}");
                    if self.ota_seen.get(&slot) != Some(&value) {
                        self.ota_seen.insert(slot, value);
                        meta_changed = true;
                    }
                }
            }
            for field in [
                format!("install-progress:{component}"),
                format!("status:{component}"),
            ] {
                let Some(value) = hash.get(&field) else {
                    continue;
                };
                let value = value.to_string();
                let slot = format!("ota.{field}");
                let unchanged = self.ota_seen.get(&slot) == Some(&value);
                // If an install fails so fast that `status:<c>` went
                // `error -> downloading -> error` between two polls, a changed
                // `error-message` or `update-version` still lets us relay the
                // new failure rather than missing it.
                let fast_repeat_error =
                    unchanged && meta_changed && field == format!("status:{component}") && value == "error";
                if unchanged && !fast_repeat_error {
                    continue;
                }
                self.ota_seen.insert(slot, value.clone());
                changes.push((component, field, value));
            }
        }
        if changes.is_empty() {
            return;
        }
        for (component, field, value) in changes {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mux: &mut self.mux,
                dbc: &mut self.dbc_handoff,
                now_ms: self.now_ms,
                bulk_busy: self.bulk.busy(),
            };
            self.ota_tunnel.receiver.on_install_field(
                self.now_ms,
                component,
                &field,
                &value,
                &mut host,
            );
        }
    }

    /// Poll `scooter:ota:<component>:req` while a phone range session is open
    /// and forward each `"range-req:<offset>:<len>"` to the phone as an
    /// outbound `ota.range_req` CTRL event (Contract 1).
    fn poll_ota_range_requests(&mut self, bus: &mut Client) -> bool {
        let Some(component) = self
            .ota_tunnel
            .receiver
            .range_session()
            .map(|session| session.component)
        else {
            return false;
        };
        let queue = ota::handoff::range_req_queue(component);
        let mut emitted = false;
        while self.ota_tunnel.receiver.range_slots_available() > 0 {
            let payload = match bus.queue_receive(&queue, 1) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(e) => {
                    log::warn!("OTA: polling {queue} failed: {e}");
                    break;
                }
            };
            let Ok(text) = std::str::from_utf8(&payload) else {
                log::warn!("OTA: non-UTF-8 request on {queue}; dropping");
                continue;
            };
            let Some(req) = ota::handoff::parse_range_req_request(text) else {
                log::warn!("OTA: ignoring malformed request on {queue}: {text:?}");
                continue;
            };
            if self.ota_tunnel.receiver.enqueue_range_req(req) {
                let event = ble_cbor::map([
                    ("offset", ble_cbor::Value::U64(req.offset)),
                    ("len", ble_cbor::Value::U64(u64::from(req.len))),
                ]);
                self.send_ctrl_event("ota.range_req", &event);
                emitted = true;
            }
        }
        emitted
    }

    /// Drop every bulk session and the tunnel's association state. Used on
    /// shutdown and a dead link, where nothing can continue to own the power
    /// inhibitor.
    fn release_bulk(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let _ = link;
        {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mux: &mut self.mux,
                dbc: &mut self.dbc_handoff,
                now_ms: self.now_ms,
                bulk_busy: false,
            };
            self.ota_tunnel.disconnect(&mut host);
        }
        self.mux.on_disconnect();
        self.session.reset();
        self.telemetry.reset();
        self.bulk.disconnect();
        self.bulk_inhibited = false;
        clear_owned_inhibitors(bus);
    }

    /// `gpsClockSync`: the `clock.synced-at` stamp while modem-service reports
    /// `source == "gps"`. Any other source (or a missing stamp) is not a
    /// confirmation and never seeds the retained clock.
    fn gps_clock_sync(bus: &mut Client) -> Option<String> {
        let hash = bus.state_get(StateKey::Clock).ok()?;
        if hash.get("source").map(|v| v.to_string()).as_deref() != Some("gps") {
            return None;
        }
        match hash.get("synced-at").map(|v| v.to_string()) {
            Some(stamp) if !stamp.is_empty() => Some(stamp),
            _ => None,
        }
    }

    /// `StartTrustedTimeMonitor`'s cadence: a 5 s initial delay, then one
    /// source sample every 5 minutes, feeding the already-seeded transition
    /// rules in [`Service::sync_trusted_time`].
    fn poll_trusted_time(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let Some(mut next) = self.trusted_time_next_ms else {
            return;
        };
        if self.now_ms < next {
            return;
        }
        while self.now_ms >= next {
            let gps_sync = Self::gps_clock_sync(bus);
            let ntp_ok = (self.ntp_probe)();
            self.sync_trusted_time(gps_sync.as_deref(), ntp_ok, link);
            next = next.saturating_add(TRUSTED_TIME_POLL_MS);
        }
        self.trusted_time_next_ms = Some(next);
    }

    /// Raise `ble`/1 on a link failure and clear it once the link works again.
    /// A bus that cannot record the fault is logged: there is no other surface.
    fn report_serial_fault(&mut self, bus: &mut Client, error: Option<&str>) {
        match error {
            Some(e) => {
                if self.serial_fault {
                    return;
                }
                log::error!("serial link failure: {e}");
                match bus.fault_raise("ble", "1", e) {
                    Ok(_) => self.serial_fault = true,
                    Err(bus_err) => log::error!("raising ble/1 fault failed: {bus_err}"),
                }
            }
            None if self.serial_fault => match bus.fault_clear("ble", "1") {
                Ok(_) => { self.serial_fault = false; log::info!("nRF serial link recovered; ble/1 cleared"); },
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
                if self.nrf_init_fault {
                    return;
                }
                match bus.fault_raise("ble", NRF_INIT_FAULT_CODE, e) {
                    Ok(_) => {
                        self.nrf_init_fault = true;
                        self.nrf_init_error = Some(e.to_string());
                    }
                    Err(bus_err) => log::error!("raising ble/2 fault failed: {bus_err}"),
                }
            }
            None if self.nrf_init_fault => match bus.fault_clear("ble", NRF_INIT_FAULT_CODE) {
                Ok(_) => {
                    self.nrf_init_fault = false;
                    self.nrf_init_error = None;
                    log::info!("nRF initialization recovered; ble/2 cleared");
                }
                Err(bus_err) => log::error!("clearing ble/2 fault failed: {bus_err}"),
            },
            None => {}
        }
    }

    /// `LINK_CAPS & 0x10` is the tunnel gate (§W3). A peer that answers CAPS
    /// without the bit is pre-tunnel firmware: flash the bundled baseline once
    /// and never open the tunnel before the bit is seen.
    fn tunnel_caps_gate(&mut self) {
        let caps = self.link.caps();
        if caps == 0 {
            // No CAPS answer yet; the gate can't run.
            return;
        }
        if caps & LINK_CAP_TUNNEL != 0 {
            self.tunnel_ready = true;
            return;
        }
        self.tunnel_ready = false;
        if self.caps_gate_done || !self.cfg.auto_update {
            return;
        }
        self.caps_gate_done = true;
        if dfu::find_latest_zip_pair(&self.cfg.firmware_dir).is_none() {
            log::warn!(
                "nRF lacks LINK_CAP_TUNNEL and no baseline bundle is installed; tunnel stays off"
            );
            return;
        }
        if self.pending_flash.is_none() {
            log::warn!("nRF lacks LINK_CAP_TUNNEL; flashing the bundled baseline");
            self.pending_flash = Some(PendingFlash::Force);
        }
    }

    /// Run the repair/re-push work the link manager asked for. A fallback
    /// re-initialises the nRF (it most likely rebooted) and renegotiates; an
    /// upshift reopens the port, so cached state is pushed again.
    fn link_effects(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.tunnel_caps_gate();
        if self.link.take_needs_reinit() {
            log::info!("link repair: re-initialising the nRF52");
            // The port was reopened: a session bound to the old association
            // cannot continue, so every bulk inhibitor is released.
            self.release_bulk(bus, link);
            if self.init_sequence(bus, link) {
                self.seen.clear();
                let _ = self.forward_watched(bus, link);
            }
            self.link.start_negotiation(self.now_ms, link);
        } else if self.link.take_needs_resync() {
            log::info!("link upshift: re-pushing cached state");
            self.seen.clear();
            let _ = self.forward_watched(bus, link);
            if self.tunnel_ready && self.sec == (0, 0, 0) {
                let _ = self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_SYNC, 1);
            }
        }
    }

    /// `publishStatus`: `ble.link-baud` / `ble.link-caps`, only on change.
    fn sync_link_status(&mut self, bus: &mut Client) {
        let status = (self.link.current_baud(), self.link.caps());
        if status == self.link_status_seen {
            return;
        }
        log::info!("link status: baud={} caps=0x{:x}", status.0, status.1);
        self.link_status_seen = status;
        let _ = bus.state_push(
            StateKey::Ble,
            &[
                ("link-baud".to_string(), Val::Text(status.0.to_string())),
                ("link-caps".to_string(), Val::Text(status.1.to_string())),
            ],
        );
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
        if self.fatal {
            return Ok(());
        }
        while let Ok(Some(payload)) = bus.queue_receive(Q_BLUETOOTH, 1) {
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
            self.pending_flash = Some(PendingFlash::Force);
            return Ok(());
        }
        if let Some(path) = command.strip_prefix("firmware-update-file:") {
            log::info!("serial DFU requested for {path}");
            self.pending_flash = Some(PendingFlash::File(PathBuf::from(path)));
            return Ok(());
        }
        let Some((msg_type, subtype, value)) = bluetooth_command_frame(command) else {
            return Ok(());
        };
        self.w_u16(link, msg_type, subtype, value)
    }

    // -------------------------------------------------------------- inbound

    /// Dispatch one validated USOCK frame.
    ///
    /// The command-origin latch has exactly one set/clear site: this function.
    /// A `0xB6` ATT write that carries a tunnel path for an established session
    /// is a peer frame, so every queue write it causes is tagged with the
    /// session's principal; anything else (including the `0xB7`/`0xB8` frames
    /// the nRF emits itself) is local. `rpc::queue` is never routed through the
    /// tag — `Q_POWER`/`Q_BLUETOOTH` consumers read their payload verbatim.
    pub fn handle_frame(
        &mut self,
        id: u8,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if self.fatal {
            return Ok(());
        }
        self.frame_origin = if id == T_BLE_TUNNEL_IN
            && payload.first().is_some_and(|p| *p <= PATH_SHARE)
            && self.session.hello_received
        {
            Origin::Remote {
                role: self.session.role.code(),
                scopes: self.session.scopes,
            }
        } else {
            Origin::Local
        };
        let result = self.dispatch_frame(id, payload, bus, link);
        self.frame_origin = Origin::Local;
        result
    }

    fn dispatch_frame(
        &mut self,
        id: u8,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        // The new tunnel: `0xB6` carries one ATT write, `0xB8` a link event.
        match id {
            T_BLE_TUNNEL_IN => {
                self.handle_tunnel_in(payload, bus, link);
                return Ok(());
            }
            T_BLE_LINK => {
                self.handle_link_event(payload, bus, link);
                return Ok(());
            }
            _ => {}
        }
        // A decode failure is logged and the frame dropped; it is not
        // propagated as a link error, so no handler runs.
        let Ok(entries) = cbor::decode(payload) else {
            log::warn!("rx: CBOR decode failed ({} bytes)", payload.len());
            return Ok(());
        };
        // The retained-clock reply is one two-key map; route it as a whole.
        if entries.iter().any(|e| e.msg_type == T_RTC) {
            self.h_rtc(&entries, bus);
            return Ok(());
        }
        for e in entries {
            log::debug!("rx msg=0x{:04x} sub=0x{:04x}", e.msg_type, e.subtype);
            match e.msg_type {
                T_BLE_DEBUG => self.h_debug(e.subtype, &e.value, bus, link)?,
                T_BLE_VERSION => self.h_version(e.subtype, &e.value, bus)?,
                T_BLE_PARAM => self.h_param(e.subtype, &e.value, bus)?,
                T_POWER_MANAGEMENT => {
                    self.h_pm(e.subtype.wrapping_sub(e.msg_type), &e.value, bus, link)?
                }
                // The firmware emits the hibernation request with its own id
                // as both the outer frame id and the inner key; route it to
                // the same handler the power-management sub-type uses.
                T_PM_HIBERNATION_REQUEST => {
                    self.h_pm(S_PM_HIBERNATION_REQUEST, &e.value, bus, link)?
                }
                T_ACCELEROMETER => {
                    self.h_accelerometer(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                T_SCOOTER_INFO => self.h_info(e.subtype, &e.value, bus, link)?,
                T_AUX_BATTERY => {
                    self.h_aux_battery(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                T_BATTERY_INFO => {
                    self.h_battery_info(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                // Power-mux state: 0 selects the auxiliary pack, else the
                // control board. The sub-key carries no further meaning.
                T_POWER_MUX => self.h_power_mux(&e.value, bus)?,
                T_LTC_CONTROL => self.h_ltc(e.subtype.wrapping_sub(e.msg_type), &e.value)?,

                T_DATA_STREAM => {
                    self.h_stream(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                // Link-management responses (CAPS/BAUD_SET/PING/STATS) drive the
                // negotiated baud state; nothing reaches the bus from here.
                T_LINK => self
                    .link
                    .on_link_message(self.now_ms, e.subtype, &e.value, link),
                // Vehicle state: the external temperature stream (subtype 4).
                T_VEHICLE_STATE => {
                    self.h_vehicle(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// BLE-09: reset info `[reason, count]` → `power-manager:nrf-reset-reason`
    /// and `nrf-reset-count`, then ACK and re-push the cached state the reset
    /// nRF lost.
    fn h_debug(
        &mut self,
        subtype: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if subtype != S_DEBUG_RESET_INFO {
            return Ok(());
        }
        let Value::Array(items) = value else {
            return Ok(());
        };
        if items.len() != 2 {
            return Ok(());
        }
        let (Some(reason), Some(count)) = (items[0].as_i64(), items[1].as_i64()) else {
            return Ok(());
        };
        bus.state_push(
            StateKey::PowerManager,
            &[
                ("nrf-reset-count".to_string(), Val::Text(count.to_string())),
                (
                    "nrf-reset-reason".to_string(),
                    Val::Text(reason.to_string()),
                ),
            ],
        )?;
        // ACK first: the nRF re-sends RESET_INFO until it sees this.
        self.w_u16(link, T_BLE_DEBUG, S_DEBUG_RESET_ACK, 0)?;
        // `resyncAfterNRFReset`: several RESET_INFOs can arrive before the ACK
        // lands; re-initialise and re-push at most once per debounce window.
        if let Some(last) = self.last_resync_ms {
            if self.now_ms.saturating_sub(last) < RESET_RESYNC_DEBOUNCE_MS {
                return Ok(());
            }
        }
        self.last_resync_ms = Some(self.now_ms);
        // The firmware rebooted and lost its cache: `InitializeNRF52` runs again
        // (which re-sends the check-in, re-enables the data stream and restarts
        // advertising), then every mirrored field is pushed.
        self.init_sequence(bus, link);
        // The rebooted firmware is back at the boot baud: negotiate again.
        self.link.start_negotiation(self.now_ms, link);
        self.seen.clear();
        self.forward_watched(bus, link)
    }

    /// The nRF's firmware version identifies it and drives the auto-update check.
    fn h_version(&mut self, subtype: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if subtype == T_BLE_VERSION + S_BLE_VERSION_HOST_SESSION {
            self.accept_host_session(value);
            return Ok(());
        }
        let is_string_key = subtype == T_BLE_VERSION + S_BLE_VERSION_STRING;
        // v1.8.x and earlier emit the version string under absolute key 0x0000.
        let text_key = subtype == 0x0000 && value.as_text().is_some();
        if !is_string_key && !text_key {
            return Ok(());
        }
        let Some(version) = value.as_text() else {
            return Ok(());
        };
        bus.state_push(
            StateKey::System,
            &[("nrf-fw-version".to_string(), Val::Text(version.clone()))],
        )?;
        // The minimum-version gate runs before any update attempt.
        let Ok(reported) = FirmwareVersion::parse(&version) else {
            // An unparseable version cannot be checked, so no update is
            // attempted: this is fatal with a fixed error message.
            log::error!("Failed to parse firmware version: {version}");
            return self.set_error_and_park(bus, "Invalid firmware version format");
        };
        if !reported.is_compatible() {
            log::error!(
                "Firmware version {version} incompatible (minimum: v{}.{}.{})",
                dfu::MIN_MAJOR,
                dfu::MIN_MINOR,
                dfu::MIN_PATCH
            );
            // An incompatible application cannot run the normal protocol,
            // but the bootloader still accepts DFU: try a staged upgrade
            // before the version is declared fatal.
            if self.cfg.auto_update {
                log::info!("Attempting upgrade of incompatible firmware {version}");
                self.check_and_update(&version, bus)?;
                if self.pending_flash.is_some() {
                    log::info!("Incompatible firmware {version} was scheduled for upgrade");
                    return Ok(());
                }
                log::warn!("No newer firmware available to upgrade incompatible version {version}");
            }
            let message = format!(
                "Firmware version {version} not supported. Minimum required: v{}.{}.{}. Please upgrade firmware.",
                dfu::MIN_MAJOR,
                dfu::MIN_MINOR,
                dfu::MIN_PATCH
            );
            return self.set_error_and_park(bus, message);
        }
        log::info!("Firmware version {version} is compatible");
        if self.cfg.auto_update {
            self.check_and_update(&version, bus)?;
        }
        Ok(())
    }

    /// `setErrorAndSleep`: publish the fatal status once, then park. The port
    /// does not block a thread — every later tick is a no-op, so the run loop
    /// still sees SIGTERM and exits cleanly.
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
        self.fatal = true;
        Ok(())
    }

    /// A fatal incompatibility was published; the service is parked.
    pub fn is_fatal(&self) -> bool {
        self.fatal
    }

    /// `[version, capabilities, nonce]`: grant the capabilities only for the
    /// pending nonce, the expected protocol version and a subset of what was
    /// requested. Anything else is ignored, and so is an ACK past the window.
    fn accept_host_session(&mut self, value: &Value) {
        let Value::Array(items) = value else {
            return;
        };
        if items.len() != 3 {
            return;
        }
        let [Some(version), Some(capabilities), Some(nonce)] =
            [items.first(), items.get(1), items.get(2)].map(|v| v.and_then(Value::as_i64))
        else {
            return;
        };
        let Some(pending) = self.pending_host_nonce else {
            return;
        };
        if self.now_ms > self.host_session_deadline_ms {
            self.pending_host_nonce = None;
            return;
        }
        if version != HOST_SESSION_PROTOCOL_VERSION as i64 || nonce != pending as i64 {
            return;
        }
        if capabilities < 0 || capabilities & !(HOST_CAP_EXTERNAL_TEMPERATURE as i64) != 0 {
            return;
        }
        self.host_capabilities = capabilities as i32;
        self.pending_host_nonce = None;
        log::info!("nRF host capabilities negotiated: 0x{capabilities:x}");
    }

    /// Retained-clock reply: exactly `{0xA0C0: {0xA0C1: epoch, 0xA0C3: token}}`.
    /// Anything unsolicited, duplicate, stale or out of window is ignored.
    fn h_rtc(&mut self, entries: &[cbor::Entry], bus: &mut Client) {
        if entries.len() != 2 {
            log::debug!("ignored malformed retained-clock reply");
            return;
        }
        let value = entries
            .iter()
            .find(|e| e.subtype == T_RTC + S_RTC_GET)
            .map(|e| &e.value);
        let token = entries
            .iter()
            .find(|e| e.subtype == T_RTC + S_RTC_TOKEN)
            .and_then(|e| e.value.as_u64());
        let (Some(value), Some(token)) = (value, token) else {
            log::debug!("ignored malformed retained-clock reply");
            return;
        };
        let Some(pending) = self.rtc_pending else {
            log::debug!("ignored unsolicited retained-clock reply");
            return;
        };
        if pending != token {
            log::debug!("ignored stale or duplicate retained-clock reply");
            return;
        }
        if self.now_ms > self.rtc_deadline_ms {
            self.rtc_pending = None;
            return;
        }
        self.rtc_pending = None;

        let Some(epoch) = value.as_i64() else {
            log::warn!("retained clock rejected: invalid state");
            return;
        };
        let now = (self.epoch_source)();
        if !self.rtc_plausible(epoch) {
            log::warn!("retained clock rejected: implausible epoch {epoch}");
            return;
        }
        let clock_already_gps = bus
            .state_get(StateKey::Clock)
            .ok()
            .and_then(|h| h.get("source").map(|v| v.to_string()))
            .as_deref()
            == Some("gps");
        if epoch <= now {
            log::info!("retained clock not applied: system clock is current");
            if !clock_already_gps && now.saturating_sub(epoch) <= 60 {
                Self::publish_clock_sync(bus, "nrf-rtc", now);
            }
            return;
        }
        match self.set_clock(epoch) {
            Ok(()) => {
                log::info!("system clock restored from retained clock: {now} -> {epoch}");
                self.persist_hwclock(epoch);
                if !clock_already_gps {
                    Self::publish_clock_sync(bus, "nrf-rtc", epoch);
                }
            }
            Err(e) => log::error!("retained clock restoration failed: {e}"),
        }
    }

    fn rtc_plausible(&self, epoch: i64) -> bool {
        epoch >= RTC_PLAUSIBLE_FROM && epoch <= rtc_holdover_limit((self.epoch_source)())
    }

    fn set_clock(&mut self, epoch: i64) -> Result<(), String> {
        match &mut self.clock_setter {
            Some(setter) => setter(epoch),
            None => set_system_clock(epoch),
        }
    }

    /// Vehicle-state subtypes; only the external temperature is streamed.
    fn h_vehicle(&mut self, relative: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if relative != S_VEHICLE_TEMPERATURE {
            return Ok(());
        }
        let Some(tenths) = value.as_i64() else {
            return Ok(());
        };
        let celsius = tenths as f64 / 10.0;
        bus.state_push(
            StateKey::Scooter,
            &[(
                "temperature".to_string(),
                Val::Text(format!("{celsius:.1}")),
            )],
        )?;
        Ok(())
    }

    /// Auxiliary battery telemetry: voltage, charge and charger status.
    fn h_aux_battery(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        let (field, text) = match relative {
            S_AUX_VOLTAGE => ("voltage", value.as_i64().map(|v| v.to_string())),
            S_AUX_CHARGE => ("charge", value.as_i64().map(|v| v.to_string())),
            S_AUX_CHARGER_STATUS => ("charge-status", value.as_text()),
            _ => return Ok(()),
        };
        if let Some(text) = text {
            bus.state_push(
                StateKey::AuxBattery,
                &[(field.to_string(), Val::Text(text))],
            )?;
        }
        Ok(())
    }

    /// `handlePowerMuxMessage`: the raw selector becomes `aux` for 0 and `cb`
    /// for anything else; a non-integer value is dropped.
    fn h_power_mux(&mut self, value: &Value, bus: &mut Client) -> Result<(), String> {
        let Some(raw) = value.as_i64() else {
            log::info!("power-mux: non-integer value ignored");
            return Ok(());
        };
        let selected = if raw == 0 { "aux" } else { "cb" };
        bus.state_push(
            StateKey::PowerMux,
            &[(
                "selected-input".to_string(),
                Val::Text(selected.to_string()),
            )],
        )?;
        Ok(())
    }

    /// Control-board fuel-gauge telemetry and its alert/protection faults.
    fn h_battery_info(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        // Sub-types that drive the fault surface instead of a plain field.
        match relative {
            S_CBB_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_alert(bits, bus);
                }
                return Ok(());
            }
            S_CBB_PROTECTION_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_protection(bits, bus);
                }
                return Ok(());
            }
            S_CBB_BATT_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_batt_status(bits, bus);
                }
                return Ok(());
            }
            _ => {}
        }

        let Some((field, text)) = cbb_field(relative, value) else {
            return Ok(());
        };
        bus.state_push(StateKey::CbBattery, &[(field.to_string(), Val::Text(text))])?;
        Ok(())
    }

    /// Sub-type 8: the first set alert bit wins; a clear mask deletes the alert.
    fn cb_alert(&mut self, bits: i64, bus: &mut Client) {
        const ALERTS: &[(u64, &str, &str)] = &[
            (
                CBB_STATUS_CURR_MIN,
                "alert:0",
                "Minimum Current Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_CURR_MAX,
                "alert:1",
                "Maximum Current Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_VOLT_MIN,
                "alert:2",
                "Minimum Voltage Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_VOLT_MAX,
                "alert:3",
                "Maximum Voltage Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_TEMP_MIN,
                "alert:4",
                "Minimum Temperature Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_TEMP_MAX,
                "alert:5",
                "Maximum Temperature Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_SOC_MIN,
                "alert:6",
                "Minimum SOC Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_SOC_MAX,
                "alert:7",
                "Maximum SOC Alert Threshold Exceeded",
            ),
        ];
        let bits = bits as u64;
        let mask = ALERTS.iter().fold(0, |m, (bit, _, _)| m | bit);
        match ALERTS.iter().find(|(bit, _, _)| bits & bit != 0) {
            Some((_, code, message)) => {
                if self.cb_alert != Some(*code) {
                    if let Some(old) = self.cb_alert.take() {
                        let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, old);
                    }
                }
                match bus.fault_raise(CB_BATTERY_FAULT_GROUP, code, message) {
                    Ok(_) => self.cb_alert = Some(*code),
                    Err(e) => log::warn!("cb-battery alert {code} not raised: {e}"),
                }
            }
            // Only a status word with none of the known bits clears the alert.
            None if bits & mask == 0 => self.clear_cb_fault(false, bus),
            None => {}
        }
    }

    /// Sub-type 11: discharging faults outrank charging faults.
    fn cb_protection(&mut self, bits: i64, bus: &mut Client) {
        let bits = bits as u64;
        let discharge = CBB_PROT_ODCP | CBB_PROT_UVP | CBB_PROT_TOOHOTD | CBB_PROT_DIEHOT;
        let charge = CBB_PROT_TOOCOLDC
            | CBB_PROT_OVP
            | CBB_PROT_OCCP
            | CBB_PROT_QOVFLW
            | CBB_PROT_TOOHOTC
            | CBB_PROT_FULL
            | CBB_PROT_DIEHOT;
        let mask = discharge | charge;
        if bits & discharge != 0 {
            self.raise_cb_fault("fault:0", "Discharging fault", bus);
        } else if bits & charge != 0 {
            self.raise_cb_fault("fault:1", "Charging fault", bus);
        } else if bits & mask == 0 {
            self.clear_cb_fault(true, bus);
        }
    }

    /// Sub-type 15: charge/discharge FET failures.
    fn cb_batt_status(&mut self, bits: i64, bus: &mut Client) {
        let bits = bits as u64;
        let mask = CBB_BATT_CHG_FET_FAIL | CBB_BATT_DISCHG_FET_FAIL | CBB_BATT_FET_FAIL_OPEN;
        if bits & CBB_BATT_CHG_FET_FAIL != 0 {
            self.raise_cb_fault("fault:2", "ChargeFET Failure-Short Detected", bus);
        } else if bits & CBB_BATT_DISCHG_FET_FAIL != 0 {
            self.raise_cb_fault("fault:3", "DischargeFET Failure-Short Detected", bus);
        } else if bits & CBB_BATT_FET_FAIL_OPEN != 0 {
            self.raise_cb_fault("fault:4", "FET Failure open", bus);
        } else if bits & mask == 0 {
            self.clear_cb_fault(true, bus);
        }
    }

    fn raise_cb_fault(&mut self, code: &'static str, message: &str, bus: &mut Client) {
        if self.cb_fault != Some(code) {
            if let Some(old) = self.cb_fault.take() {
                let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, old);
            }
        }
        match bus.fault_raise(CB_BATTERY_FAULT_GROUP, code, message) {
            Ok(_) => self.cb_fault = Some(code),
            Err(e) => log::warn!("cb-battery fault {code} not raised: {e}"),
        }
    }

    /// `protection` selects the protection/battery slot; otherwise the alert.
    fn clear_cb_fault(&mut self, protection: bool, bus: &mut Client) {
        let slot = if protection {
            &mut self.cb_fault
        } else {
            &mut self.cb_alert
        };
        if let Some(code) = slot.take() {
            let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, code);
        }
    }

    /// BLE-05: pairing PIN, plus MAC/bond-status mirrors.
    fn h_param(&mut self, subtype: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        match subtype {
            k if k == T_BLE_PARAM + S_BLE_PARAM_MAC => {
                if let Some(mac) = value.as_text() {
                    bus.state_push(
                        StateKey::Ble,
                        &[("mac-address".to_string(), Val::Text(mac))],
                    )?;
                }
            }
            k if k == T_BLE_PARAM + S_BLE_PIN_DISPLAY => {
                if let Some(pin) = value.as_text() {
                    bus.state_push(StateKey::Ble, &[("pin-code".to_string(), Val::Text(pin))])?;
                }
            }
            k if k == T_BLE_PARAM + S_BLE_PIN_REMOVE => {
                // Removed on both sides: the field is cleared, not left stale.
                bus.state_push(
                    StateKey::Ble,
                    &[("pin-code".to_string(), Val::Text(String::new()))],
                )?;
            }
            k if k == T_BLE_PARAM + S_BLE_STATUS => {
                if let Some(status) = value.as_text() {
                    // The phone dropped: no file-transfer session can continue
                    // over the next association, so drop it and its inhibitor.
                    if status == "disconnected" {
                        self.bulk.disconnect();
                        let _ = bus.set_remove("power:inhibits", "ble-files");
                    }
                    bus.state_push(StateKey::Ble, &[("status".to_string(), Val::Text(status))])?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// BLE-08/BLE-10: hibernation and reboot requests from the nRF.
    fn h_pm(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match relative {
            S_PM_STATE => {
                if value.as_i64() == Some(0) {
                    // The nRF acked the suspending state and has retuned itself.
                    // Drop the port to the boot baud first: the reopen is
                    // wire-silent, so nothing can wake the iMX before
                    // pm-service commits the suspend.
                    self.link.downshift_for_suspend(link);
                    self.needs_wake_recovery = true;
                    self.wake_recovered_seq = None;
                    bus.state_push(
                        StateKey::PowerManager,
                        &[(
                            "power-state-sent".to_string(),
                            Val::Text("suspending".to_string()),
                        )],
                    )?;
                }
            }
            S_PM_HIBERNATION_REQUEST => {
                // A non-integer request is not a hibernation command: drop it.
                if let Some(kind) = value.as_u64() {
                    let cmd = if kind == HIBERNATION_MANUAL as u64 {
                        "hibernate-manual"
                    } else {
                        "hibernate-auto"
                    };
                    bus.queue_send(Q_POWER, cmd.as_bytes())?;
                    log::info!("nRF power request queued: {cmd}");
                }
            }
            S_PM_REBOOT_REQUEST => {
                // Soft reboot: Linux reboots; pm-service owns the path.
                bus.queue_send(Q_POWER, b"reboot")?;
                log::info!("nRF reboot request queued");
            }
            S_PM_WAKE_TIMER_SET => {
                let ack = value.as_u64().unwrap_or(0);
                let armed = if ack > 0 { "true" } else { "false" };
                log::info!("nRF wake timer acknowledgement seconds={ack} armed={armed}");
                bus.state_push(
                    StateKey::PowerManager,
                    &[
                        ("wake-timer-armed".to_string(), Val::Text(armed.to_string())),
                        (
                            "wake-timer-ack-seconds".to_string(),
                            Val::Text(ack.to_string()),
                        ),
                    ],
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Accelerometer wake events reach the alarm path, including the
    /// `subtype == 0` firmware quirk.
    fn h_accelerometer(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        let kind = match relative {
            S_ACCEL_WAKE_SUSPEND => Some("edge"),
            S_ACCEL_WAKE_HIBERNATION => Some("wake-hibernation"),
            // Quirk: outer id and inner key both collapse to 0x0200, and the
            // intended sub-type arrives in the value.
            0 => match value.as_u64() {
                Some(0x0201) => Some("edge"),
                Some(0x0202) => Some("wake-hibernation"),
                _ => None,
            },
            _ => None,
        };
        let Some(kind) = kind else {
            return Ok(());
        };
        log::info!("nRF motion wake event kind={kind}");
        let payload = format!("{{\"timestamp\":{},\"type\":\"{kind}\"}}", self.now_ms);
        bus.topic_publish(T_MOTION_INTERRUPT, payload.as_bytes(), 0)?;
        Ok(())
    }

    /// LTC4020 control/status replies from the nRF.
    fn h_ltc(
        &mut self,
        relative: u16,
        value: &Value,
    ) -> Result<(), String> {
        let Some(result) = value.as_i64() else {
            log::warn!("could not decode the LTC control response: {value:?}");
            return Ok(());
        };
        match relative {
            k if k == S_LTC_SET || k == S_LTC_FORCE_SET => {
                if !self.ltc_pending {
                    return Ok(());
                }
                self.ltc_pending = false;
                self.ltc_status = match result {
                    0 => "ok".to_string(),
                    -1 => "error:unsafe".to_string(),
                    -2 => "error:invalid".to_string(),
                    other => format!("error:{other}"),
                };
                Ok(())
            }
            k if k == S_LTC_STATUS => {
                if !self.ltc_pending {
                    return Ok(());
                }
                self.ltc_pending = false;
                self.ltc_status = if result != 0 { "on" } else { "off" }.to_string();
                Ok(())
            }
            _ => {
                log::warn!("unknown LTC control relative subtype: {relative}");
                Ok(())
            }
        }
    }

    /// Scooter info updates from the nRF (system time, mileage, software version).
    fn h_info(
        &mut self,
        subtype: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match subtype {
            k if k == T_SCOOTER_INFO + S_INFO_SYSTEM_TIME => match value.as_text() {
                Some(timestamp) => match self.set_system_time_epoch(&timestamp, link) {
                    Ok((epoch, seeded)) => {
                        if seeded {
                            Self::publish_clock_sync(bus, "ble", epoch);
                        }
                    }
                    Err(e) => log::error!("failed to set system time: {e}"),
                },
                None => log::warn!("could not decode system time value"),
            },
            k if k == T_SCOOTER_INFO + S_INFO_MILEAGE => {
                let text = value
                    .as_text()
                    .unwrap_or_else(|| value.as_i64().map(|v| v.to_string()).unwrap_or_default());
                if let Ok(n) = text.parse::<i64>() {
                    bus.state_push(
                        StateKey::EngineEcu,
                        &[("odometer".to_string(), Val::Int(n))],
                    )?;
                }
            }
            k if k == T_SCOOTER_INFO + S_INFO_SOFTWARE_VERSION => {
                if let Some(v) = value.as_text() {
                    bus.state_push(
                        StateKey::System,
                        &[("mdb-version".to_string(), Val::Text(v))],
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn h_stream(&mut self, relative: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if relative == S_DATA_STREAM_ENABLE {
            if let Some(v) = value.as_u64() {
                bus.state_push(
                    StateKey::AuxBattery,
                    &[("data-stream-enable".to_string(), Val::Text(v.to_string()))],
                )?;
            }
        }
        Ok(())
    }

    /// The only place this service writes to a vehicle command queue. The
    /// origin latched in `handle_frame` travels with the verb so the consumer
    /// can authorize it. Non-vehicle queues keep plain `queue_send`.
    fn bus_command(&mut self, bus: &mut Client, queue: &str, verb: &[u8]) -> Result<(), String> {
        bus.queue_send_tagged(queue, self.frame_origin, verb)
    }

    // -------------------------------------------------------------- outbound

    /// Read every watched key and forward the fields that changed. On the first
    /// pass nothing is cached, so this also serves as the initial state push.
    fn forward_watched(&mut self, bus: &mut Client, link: &mut dyn NrfLink) -> Result<(), String> {
        for (key, fields) in WATCH {
            let Ok((hash, gens)) = bus.state_get_gen(*key) else {
                continue;
            };
            for field in *fields {
                let Some(value) = hash.get(*field) else {
                    continue;
                };
                let text = value.to_string();
                // A cleared pairing PIN is the removal command; every other
                // watched field only forwards truthy values.
                let clearing_pin = *key == StateKey::Ble && *field == "pin-code";
                if text.is_empty() && !clearing_pin {
                    continue;
                }
                let generation = gens.get(*field).copied().unwrap_or(0);
                let slot = format!("{key:?}.{field}");
                if self.seen.get(&slot) == Some(&(text.clone(), generation)) {
                    continue;
                }
                self.emit(*key, field, &text, &hash, bus, link)?;
                // Only a delivered value is marked seen: a failed write must be
                // retried on the next tick instead of being lost.
                self.seen.insert(slot, (text, generation));
            }
        }
        Ok(())
    }

    fn emit(
        &mut self,
        key: StateKey,
        field: &str,
        value: &str,
        hash: &Hash,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match (key, field) {
            (StateKey::Vehicle, "state") => {
                if let Some(v) = vehicle_state_to_int(value) {
                    self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_STATE, v)?;
                }
            }
            (StateKey::Vehicle, "seatbox:lock") => {
                let open = if value == "open" { 1 } else { 0 };
                self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_SEATBOX, open)?;
            }
            (StateKey::Vehicle, "handlebar:lock-sensor") => {
                let unlocked = u16::from(value == "unlocked");
                self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_HANDLEBAR, unlocked)?;
            }
            (StateKey::EngineEcu, "odometer") => {
                if let Ok(n) = value.parse::<i32>() {
                    self.w_i32(link, T_SCOOTER_INFO, S_INFO_MILEAGE, n)?;
                }
            }
            (StateKey::System, "mdb-version") => {
                self.w_text(link, T_SCOOTER_INFO, S_INFO_SOFTWARE_VERSION, value)?
            }
            (StateKey::Battery0 | StateKey::Battery1, _) => {
                let slot1 = key == StateKey::Battery1;
                let subtype = match field {
                    "state" => {
                        if slot1 {
                            S_BAT_SLOT1_STATE
                        } else {
                            S_BAT_SLOT0_STATE
                        }
                    }
                    "present" => {
                        if slot1 {
                            S_BAT_SLOT1_PRESENT
                        } else {
                            S_BAT_SLOT0_PRESENT
                        }
                    }
                    "cycle-count" => {
                        if slot1 {
                            S_BAT_SLOT1_CYCLES
                        } else {
                            S_BAT_SLOT0_CYCLES
                        }
                    }
                    "charge" => {
                        if slot1 {
                            S_BAT_SLOT1_CHARGE
                        } else {
                            S_BAT_SLOT0_CHARGE
                        }
                    }
                    _ => return Ok(()),
                };
                let n = match field {
                    "state" => battery_state_to_int(value),
                    "present" => u16::from(matches!(value, "true" | "1")),
                    _ => value.parse::<u16>().unwrap_or(0),
                };
                self.w_u16(link, T_BATTERY, subtype, n)?;
            }
            (StateKey::PowerManager, "state") => self.emit_pm_state(value, hash, bus, link)?,
            (StateKey::PowerManager, "wakeup-seq") => match value.parse::<u64>() {
                Ok(seq) if seq > self.last_wakeup_seq => {
                    self.perform_post_wake_recovery(link)?;
                    self.last_wakeup_seq = seq;
                    self.needs_wake_recovery = false;
                    self.wake_recovered_seq = Some(seq);
                }
                Ok(_) => {}
                Err(e) => log::warn!("invalid wakeup-seq {value:?}: {e}"),
            },
            (StateKey::PowerManager, "wake-timer-seconds") => match value.parse::<u32>() {
                Ok(seconds) => self.w_i32(
                    link,
                    T_POWER_MANAGEMENT,
                    S_PM_WAKE_TIMER_SET,
                    seconds as i32,
                )?,
                Err(e) => log::warn!("invalid wake-timer-seconds {value:?}: {e}"),
            },
            (StateKey::Navigation, "destination") => {
                let active = u16::from(!value.is_empty());
                self.w_u16(link, T_SCOOTER_INFO, S_INFO_NAVIGATION_ACTIVE, active)?;
            }
            (StateKey::Alarm, "status") => {
                self.w_text(link, T_ALARM, S_ALARM_STATUS, value)?;
                let armed = u16::from(matches!(
                    value,
                    "armed" | "level-1-triggered" | "level-2-triggered"
                ));
                self.w_u16(link, T_ALARM, S_ALARM_MOTION_ARMED, armed)?;
            }
            (StateKey::Alarm, "trigger:source") => {
                // The source and its timestamp travel joined by a comma.
                let timestamp = hash
                    .get("trigger:timestamp")
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                self.w_text(
                    link,
                    T_ALARM,
                    S_ALARM_LAST_TRIGGER,
                    &format!("{value},{timestamp}"),
                )?;
            }
            (StateKey::Keycard, "authentication") if value == "passed" => {
                // Physical bootstrap (D4). Only `scootie-keycard` publishes
                // this, on a real credential at the reader; a bus state change
                // is not a BLE request, so no share-path session can produce
                // it. The `tap` counter makes each tap distinct, so a repeat
                // tap re-arms but a re-sent identical hash does not.
                let kind = hash.get("type").map(|v| v.to_string()).unwrap_or_default();
                let tap = hash.get("tap").map(|v| v.to_string()).unwrap_or_default();
                if kind == "scooter" && self.keycard_armed_tap.as_deref() != Some(tap.as_str())
                {
                    let frame = usock::try_encode_frame(
                        T_BLE_PAIRING_WINDOW,
                        &[PAIRING_BOOTSTRAP_TTL_S],
                    )
                    .map_err(|e| e.to_string())?;
                    link.write(&frame).map_err(|e| e.to_string())?;
                    log::info!(
                        "window armed by keycard authentication, ttl={PAIRING_BOOTSTRAP_TTL_S}s"
                    );
                    self.keycard_armed_tap = Some(tap);
                }
            }
            (StateKey::Ble, "pin-code") if value.is_empty() => {
                self.w_u16(link, T_BLE_PARAM + S_BLE_PIN_REMOVE, 0, 1)?
            }
            _ => {}
        }
        Ok(())
    }

    /// BLE-08: the power-manager's state gates the data stream and asks the nRF
    /// for the hibernation level.
    fn emit_pm_state(
        &mut self,
        state: &str,
        hash: &Hash,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        let level = match state {
            "running" => 1,
            "suspending" => 0,
            "hibernating" | "hibernating-manual" | "hibernating-timer" | "hibernating-for"
            | "hibernating-l2" => 2,
            "suspending-imminent" | "suspending-pending" => 3,
            "hibernating-imminent"
            | "hibernating-manual-imminent"
            | "hibernating-timer-imminent"
            | "hibernating-for-imminent"
            | "hibernating-pending"
            | "hibernating-manual-pending"
            | "hibernating-timer-pending"
            | "hibernating-for-pending" => 4,
            "reboot" => 5,
            // reboot-imminent / reboot-pending present as running.
            "reboot-imminent" | "reboot-pending" => 1,
            _ => 1,
        };
        self.w_u16(link, T_POWER_MANAGEMENT, S_PM_STATE, level)?;

        match state {
            "suspending" => {
                self.needs_wake_recovery = true;
                self.wake_recovered_seq = None;
            }
            "suspending-imminent" => {
                self.needs_wake_recovery = true;
                self.wake_recovered_seq = None;
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
            }
            "running" => {
                let current_seq = wakeup_seq_from_hash(hash);
                let already_recovered =
                    current_seq.is_some() && current_seq == self.wake_recovered_seq;
                if self.needs_wake_recovery && !already_recovered {
                    self.perform_post_wake_recovery(link)?;
                    self.needs_wake_recovery = false;
                    if let Some(seq) = current_seq {
                        if seq > self.last_wakeup_seq {
                            self.last_wakeup_seq = seq;
                        }
                        self.wake_recovered_seq = Some(seq);
                    }
                }
            }
            "hibernating" | "hibernating-manual" | "hibernating-timer" | "hibernating-for" => {
                self.needs_wake_recovery = true;
                self.wake_recovered_seq = None;
                // Silence the stream first, so nothing wakes the iMX again.
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
                self.w_u16(link, T_POWER_MANAGEMENT, S_PM_POWER_REQUEST, HIBERNATION_L1)?;
                bus.state_push(
                    StateKey::PowerManager,
                    &[(
                        "power-state-sent".to_string(),
                        Val::Text(state.to_string()),
                    )],
                )?;
            }
            "hibernating-l2" => {
                self.needs_wake_recovery = true;
                self.wake_recovered_seq = None;
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
                self.w_u16(link, T_POWER_MANAGEMENT, S_PM_POWER_REQUEST, HIBERNATION_L2)?;
                bus.state_push(
                    StateKey::PowerManager,
                    &[(
                        "power-state-sent".to_string(),
                        Val::Text(state.to_string()),
                    )],
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Re-enable the nRF data stream and renegotiate the 1 Mbaud UART link
    /// after resuming from suspend.
    fn perform_post_wake_recovery(&mut self, link: &mut dyn NrfLink) -> Result<(), String> {
        self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 1)?;
        self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_SYNC, 1)?;
        // Resume: the port is back at the boot baud, so renegotiate the
        // fast link behind the stream restart.
        self.link.start_negotiation(self.now_ms, link);
        Ok(())
    }

    /// BLE-06: compare the nRF's firmware against the shipped bundle, publish
    /// the resulting DFU plan and queue the flash for the next tick.
    ///
    /// `ble.firmware-update-status` follows the updater: `checking`, `idle`,
    /// then `updating` before the manifest is read and `failed:manifest` if it
    /// cannot be. The terminal statuses (`success`, `failed:nrfupdate`,
    /// `failed:dfu`, `failed:reconnect`) are published by
    /// [`Service::run_pending_flash`] once the tool runs. A
    /// `firmware-update-file:` path that fails the local file check there is
    /// `failed:file`; the tool never runs.
    fn check_and_update(&mut self, current: &str, bus: &mut Client) -> Result<(), String> {
        self.set_fw_status(bus, "checking")?;
        let Ok(installed) = FirmwareVersion::parse(current) else {
            return self.set_fw_status(bus, "idle");
        };
        let Some(pair) = dfu::find_latest_zip_pair(&self.cfg.firmware_dir) else {
            // No zip pair: "No firmware zip pair found", status idle.
            return self.set_fw_status(bus, "idle");
        };
        let Ok(target) = FirmwareVersion::parse(&pair.version) else {
            return self.set_fw_status(bus, "idle");
        };
        if !target.is_newer_than(&installed) {
            return self.set_fw_status(bus, "idle");
        }

        // `runStagedUpdate` sets the visible status before reading the zips.
        self.set_fw_status(bus, "updating")?;
        let Ok(bl_info) = dfu::parse_zip_dfu_info(&pair.bl_path) else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Some(bl_target) = bl_info.bootloader() else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Ok(app_info) = dfu::parse_zip_dfu_info(&pair.app_path) else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Some(app_target) = app_info.application() else {
            return self.set_fw_status(bus, "failed:manifest");
        };

        let plan = dfu::build_dfu_plan(
            &pair,
            0,
            bl_target.fw_version,
            app_target.fw_version,
        );
        self.plan = Some(plan);
        // The handler never blocks on the tool; the tick runs the update.
        self.pending_flash = Some(PendingFlash::Version(current.to_string()));
        Ok(())
    }

    /// Run a queued flash with the real tool. Every outcome is a status and
    /// (on failure) a `ble`/3 fault; none is fatal to the loop.
    fn run_pending_flash(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let Some(pending) = self.pending_flash.take() else {
            return;
        };
        let reconnected = {
            let mut clock = ServiceClock {
                now_ms: &mut self.now_ms,
                real: self.fw_real_sleeps,
            };
            let mut control = ServiceLinkControl {
                manager: &mut self.link,
                wire: link,
                reconnected: false,
            };
            let mut dfu_bus = ServiceDfuBus { bus };
            match pending {
                PendingFlash::Version(current) => {
                    let result = self.firmware.check_and_update(
                        &current,
                        &mut *self.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(outcome) => log::info!("firmware update check: {outcome:?}"),
                        Err(e) => log::warn!("firmware update failed: {e}"),
                    }
                }
                PendingFlash::Force => {
                    let result = self.firmware.force_update(
                        &mut *self.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(()) => log::info!("forced firmware update finished"),
                        Err(e) => log::warn!("forced firmware update failed: {e}"),
                    }
                }
                PendingFlash::File(path) => {
                    if let Some(problem) = firmware_file_problem(&path) {
                        log::warn!("refusing nRF DFU from {}: {problem}", path.display());
                        if let Err(e) =
                            self.set_fw_status(bus, crate::firmware_update::STATUS_FAILED_FILE)
                        {
                            log::warn!("publishing firmware-update-status failed: {e}");
                        }
                        return;
                    }
                    let result = self.firmware.perform_update(
                        &path,
                        &mut *self.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(()) => log::info!("streamed nRF DFU finished"),
                        Err(e) => log::warn!("streamed nRF DFU failed: {e}"),
                    }
                }
            }
            control.reconnected
        };
        if reconnected {
            self.after_flash_reconnect(bus, link);
        }
    }

    /// Bootstrap recovery for a device stuck in its bootloader: flash the
    /// newest pair and return the link to the service's control. A failure is
    /// logged and the normal init sequence still runs (degraded mode).
    fn recover_from_dfu(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let reconnected = {
            let mut clock = ServiceClock {
                now_ms: &mut self.now_ms,
                real: self.fw_real_sleeps,
            };
            let mut control = ServiceLinkControl {
                manager: &mut self.link,
                wire: link,
                reconnected: false,
            };
            let mut dfu_bus = ServiceDfuBus { bus };
            let result = self.firmware.recover_from_dfu(
                &mut *self.fw_runner,
                &mut clock,
                &mut control,
                &mut dfu_bus,
            );
            match &result {
                Ok(()) => log::info!("DFU recovery completed"),
                Err(e) => log::warn!("DFU recovery failed: {e}; continuing startup"),
            }
            control.reconnected
        };
        if reconnected {
            // The port was closed and reopened: no stale partial frame.
            self.decoder = Decoder::new();
        }
    }

    /// Re-initialise and renegotiate after a flash returned the port.
    fn after_flash_reconnect(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.decoder = Decoder::new();
        self.init_sequence(bus, link);
        // Negotiate before pushing state: the nRF switches baud only once its TX
        // ring drains, and the state burst's replies queue in that same ring. A
        // push here made the upshift miss its window and both sides fell back to
        // 115200. The push happens when the negotiation completes instead.
        self.link.start_negotiation(self.now_ms, link);
    }

    // -------------------------------------------------------------- tunnel

    /// `0xB8`: connection, TX, MTU, security and drop events.
    fn handle_link_event(&mut self, payload: &[u8], bus: &mut Client, link: &mut dyn NrfLink) {
        let Some((event, rest)) = payload.split_first() else {
            return;
        };
        let mtu_of = |bytes: &[u8]| -> Option<u16> {
            (bytes.len() >= 2).then(|| u16::from_le_bytes([bytes[0], bytes[1]]))
        };
        match *event {
            LINK_EV_CONNECTED => {
                // A new connection starts a new session; nothing carries over.
                self.mux.on_disconnect();
                self.session.reset();
                self.telemetry.reset();
                self.bulk.disconnect();
                let mtu = mtu_of(rest).unwrap_or(23);
                self.session.set_mtu(mtu);
                self.mux.set_mtu(mtu);
                self.bulk.set_max_fragment(mux::max_fragment(mtu));
                if rest.len() >= 8 {
                    let addr = &rest[2..8];
                    // SoftDevice ble_gap_addr_t.addr is LSB-first on the wire;
                    // format MSB-first (`addr[5]:addr[4]:...:addr[0]`).
                    self.session.peer = addr
                        .iter()
                        .rev()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(":");
                }
                // CONNECTED's security level is always 1; ownership waits for
                // SEC_CHANGED.
                self.sec = (0, 1, 0);
            }
            LINK_EV_DISCONNECTED => {
                if self.session.hello_received || self.ota_tunnel.busy() {
                    log::info!("tunnel peer disconnected");
                }
                self.end_tunnel_session(bus, link);
            }
            LINK_EV_TX_READY => {
                if !self.tunnel_ready {
                    log::warn!("TX_READY before LINK_CAP_TUNNEL; the tunnel stays off");
                }
                if let Some(path) = rest.first() {
                    self.session.path = *path;
                }
                let mtu = mtu_of(rest.get(1..).unwrap_or(&[])).unwrap_or(self.session.mtu);
                self.session.set_mtu(mtu);
                self.mux.on_tx_ready(mtu);
                self.bulk.set_max_fragment(mux::max_fragment(mtu));
            }
            LINK_EV_TX_DISABLED => {
                if rest.first().is_none_or(|&path| path == self.session.path) {
                    if self.session.hello_received || self.ota_tunnel.busy() {
                        log::info!("tunnel TX notifications disabled by peer");
                    }
                    self.end_tunnel_session(bus, link);
                }
            }
            LINK_EV_MTU_CHANGED => {
                if let Some(mtu) = mtu_of(rest) {
                    self.session.set_mtu(mtu);
                    self.mux.set_mtu(mtu);
                    self.bulk.set_max_fragment(mux::max_fragment(mtu));
                }
            }
            LINK_EV_SEC_CHANGED => {
                if rest.len() >= 3 {
                    self.sec = (rest[0], rest[1], rest[2]);
                }
            }
            LINK_EV_DROP => {
                if rest.get(4) == Some(&DROP_TX_FULL) {
                    log::warn!("nRF dropped a tunnel frame (TX_FULL): {:?}", rest);
                } else {
                    log::debug!("nRF dropped a tunnel frame: {:?}", rest);
                }
            }
            other => log::warn!("unknown 0xB8 event {other:#04x}"),
        }
        self.flush_outbound(link);
    }

    /// `0xB6`: one ATT write relayed by the nRF (`[path][fragment]`).
    fn handle_tunnel_in(&mut self, payload: &[u8], bus: &mut Client, link: &mut dyn NrfLink) {
        let Some((path, fragment)) = payload.split_first() else {
            return;
        };
        if !self.tunnel_ready {
            // Never answer a tunnel frame before the caps gate opens: the peer
            // does not speak this protocol yet.
            return;
        }
        if !self.session.hello_received {
            self.session.path = *path;
        }
        let events = match self.mux.ingest(fragment, self.now_ms) {
            Ok(events) => events,
            Err(e) => {
                log::warn!("dropping malformed tunnel fragment: {e}");
                return;
            }
        };
        for event in events {
            match event {
                Inbound::Message {
                    channel: CH_CTRL,
                    payload,
                } => self.handle_ctrl_request(&payload, bus, link),
                Inbound::Message {
                    channel: CH_BULK,
                    payload,
                } => match bulk::decode_data_frame(&payload) {
                    Ok((session, offset, data)) => {
                        if let Err(code) = self.bulk.write_data(session, offset, data) {
                            log::warn!("bulk write rejected: error {code}");
                        }
                    }
                    Err(_) => log::warn!("malformed BULK data frame"),
                },
                Inbound::Message {
                    channel: CH_OTA,
                    payload,
                } => {
                    let mut host = TunnelHost {
                        bus: &mut *bus,
                        mux: &mut self.mux,
                        dbc: &mut self.dbc_handoff,
                        now_ms: self.now_ms,
                        bulk_busy: self.bulk.busy(),
                    };
                    if self
                        .ota_tunnel
                        .on_data(&payload, self.now_ms, &mut host)
                        .is_err()
                    {
                        log::warn!("OTA data frame rejected");
                    }
                }
                Inbound::Message { channel: CH_TELEM, .. } => {}
                Inbound::Message { .. } => {}
                Inbound::Link(LinkFrame::Ping { nonce }) => {
                    self.mux.send_link(&LinkFrame::Pong { nonce });
                }
                Inbound::Link(other) => log::debug!("LINK event: {other:?}"),
                Inbound::Timeout { channel, msg_id } => {
                    log::warn!("tunnel timeout on channel {channel}: msg {msg_id}");
                    self.end_tunnel_session(bus, link);
                    break;
                }
                Inbound::Silence => {
                    log::warn!("tunnel silence timeout; ending the session");
                    self.end_tunnel_session(bus, link);
                    break;
                }
            }
            self.pump_bulk_reads();
            self.flush_outbound(link);
        }
        // A LINK frame can release credits or retire a BULK chunk without
        // producing an event (a bare WINDOW or ACK); pump and flush now.
        self.pump_bulk_reads();
        self.flush_outbound(link);
    }

    /// One CTRL message: decode the request envelope, dispatch, answer.
    fn handle_ctrl_request(&mut self, payload: &[u8], bus: &mut Client, link: &mut dyn NrfLink) {
        let Ok(request) = ble_cbor::decode(payload) else {
            log::warn!("CTRL payload is not CBOR ({} bytes)", payload.len());
            return;
        };
        let method = request.u16_field("m").unwrap_or(0);
        let req_id = request.u32_field("i").unwrap_or(0);
        let p = request.get("p").cloned().unwrap_or(ble_cbor::Value::Null);
        // The one scope decision for every method, intercepted or dispatched:
        // an id absent from the table is `e=2` before any handler,
        // a known id outside the session's scopes is `e=3`. `authorize` owns
        // both codes in that order; nothing below re-checks a scope.
        let principal = self.session.principal();
        if let Err(code) =
            scootie_access::authorize(&principal, scootie_access::MethodId(method))
        {
            self.send_ctrl_response(req_id, Err(code));
            return;
        }
        // The keycard driver takes one command at a time; the reply waits for
        // its `command-result` state change.
        if matches!(method, M_KEYCARD_ADD | M_KEYCARD_REMOVE | M_KEYCARD_PHONE_REMOVE) {
            self.keycard_command(method, &p, req_id, bus, link);
            return;
        }
        // Methods intercepted below never reach `rpc::dispatch`, so their
        // grant re-check happens here.
        if self.session.grant.is_some()
            && matches!(
                method,
                M_OTA_START
                    | M_OTA_COMPLETE
                    | M_OTA_ABORT
                    | M_OTA_STATUS
                    | M_OTA_RANGE_OPEN
                    | M_OTA_RANGE_REQ
                    | M_OTA_RANGE_END
                    | M_SYSTEM_LTC
                    | M_SYSTEM_TIME_SET
                    | M_SYSTEM_DBC_POWER
            )
        {
            let now_s = (self.epoch_source)() as u64;
            if let Some(code) = rpc::recheck_grant(&mut self.session, &self.shares, now_s) {
                self.telemetry.reset();
                self.send_ctrl_event(scootie_access::SESSION_REVOKED_EVENT, &ble_cbor::map([]));
                let unscoped = METHODS
                    .iter()
                    .find(|(id, _, _)| *id == method)
                    .is_some_and(|(_, _, scope)| *scope == 0);
                if !unscoped {
                    self.send_ctrl_response(req_id, Err(code));
                    self.flush_outbound(link);
                    return;
                }
            }
        }
        let mut rpc_events: Vec<(String, ble_cbor::Value)> = Vec::new();
        let mut rpc_end_session = false;
        let result: Result<Option<ble_cbor::Value>, u16> = match method {
            M_SESSION_HELLO => self.session_hello(&p, bus).map(Some),
            M_OTA_START | M_OTA_COMPLETE | M_OTA_ABORT | M_OTA_STATUS | M_OTA_RANGE_OPEN
            | M_OTA_RANGE_REQ | M_OTA_RANGE_END => {
                self.ota_method(method, &p, bus, link).map(Some)
            }
            M_SYSTEM_LTC => self.ltc_method(&p, link).map(Some),
            M_SYSTEM_TIME_SET => self.time_method(&p, bus, link).map(Some),
            M_SYSTEM_DBC_POWER => self.dbc_method(&p, bus, req_id, link),
            M_ACCESS_PAIRING_OPEN => self.pairing_open(&p, link).map(Some),
            _ => {
                let now_s = (self.epoch_source)() as u64;
                let scooter_id = self.session.scooter_id.clone();
                let mut ctx = rpc::RpcCtx {
                    bus: &mut *bus,
                    session: &mut self.session,
                    telemetry: &mut self.telemetry,
                    shares: &mut self.shares,
                    bulk: &mut self.bulk,
                    scooter_id,
                    now_ms: self.now_ms,
                    now_s,
                    events: &mut rpc_events,
                    end_session: &mut rpc_end_session,
                    origin: self.frame_origin,
                };
                rpc::dispatch(&mut ctx, method, &p).map(Some)
            }
        };
        for (name, payload) in rpc_events {
            self.send_ctrl_event(&name, &payload);
        }
        match result {
            Ok(Some(value)) => self.send_ctrl_response(req_id, Ok(value)),
            Ok(None) => {}
            Err(code) => {
                self.send_ctrl_response(req_id, Err(code));
                // A refused or incompatible HELLO answers first, then ends the
                // session (the answer must leave before the mux is cleared).
                if method == M_SESSION_HELLO && matches!(code, E_BAD_VERSION | E_DENIED) {
                    self.flush_outbound(link);
                    self.end_tunnel_session(bus, link);
                }
            }
        }
        if rpc_end_session {
            // Five failed redeems: the answer leaves first, then the session.
            self.flush_outbound(link);
            self.end_tunnel_session(bus, link);
        }
    }

    /// One keycard command: only one may be outstanding. Its reply is
    /// the `Keycard.command-result` change, or `e=8` after five seconds.
    fn keycard_command(
        &mut self,
        method: u16,
        p: &ble_cbor::Value,
        req_id: u32,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) {
        let now_s = (self.epoch_source)() as u64;
        if let Some(code) = rpc::recheck_grant(&mut self.session, &self.shares, now_s) {
            self.send_ctrl_event(scootie_access::SESSION_REVOKED_EVENT, &ble_cbor::map([]));
            self.send_ctrl_response(req_id, Err(code));
            self.flush_outbound(link);
            return;
        }
        if self.keycard_wait.is_some() {
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        }
        // `(queue item, fingerprint the item must remove)`.
        let command = match method {
            M_KEYCARD_ADD => p.text_field("uid").map(|uid| (format!("add:{uid}"), None)),
            M_KEYCARD_REMOVE => p.text_field("uid").map(|uid| (format!("remove:{uid}"), None)),
            M_KEYCARD_PHONE_REMOVE => p.text_field("fingerprint").map(|fp| {
                // The driver's one spelling is `phone:remove:<FP>` and it
                // reports `phone-removed:<FP>`; the fingerprint is upper-case
                // hex, so normalise it at this, the only send site.
                let fp = fp.to_ascii_uppercase();
                (format!("phone:remove:{fp}"), Some(fp))
            }),
            _ => None,
        };
        let Some((command, phone)) = command else {
            self.send_ctrl_response(req_id, Err(E_INVALID));
            return;
        };
        let generation = bus
            .state_get_gen(StateKey::Keycard)
            .ok()
            .and_then(|(_, gens)| gens.get("command-result").copied())
            .unwrap_or(0);
        if let Err(e) = bus.queue_send(Q_KEYCARD, command.as_bytes()) {
            log::warn!("queueing keycard command failed: {e}");
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        }
        self.keycard_wait = Some(KeycardWait {
            req_id,
            deadline_ms: self.now_ms.saturating_add(KEYCARD_RESULT_TIMEOUT_MS),
            generation,
            phone,
        });
    }

    /// Complete a serialized keycard command once the driver changed
    /// `command-result` (or the five-second deadline expired).
    fn poll_keycard(&mut self, bus: &mut Client) {
        let Some(wait) = self.keycard_wait.as_ref() else {
            return;
        };
        let observed = bus
            .state_get_gen(StateKey::Keycard)
            .ok()
            .and_then(|(hash, gens)| {
                let generation = gens.get("command-result").copied()?;
                (generation != wait.generation).then(|| {
                    let field = |key: &str| {
                        hash.get(key).map(|v| v.to_string()).unwrap_or_default()
                    };
                    (field("command-result"), field("command-error"))
                })
            });
        let Some((result, error)) = observed else {
            if self.now_ms >= wait.deadline_ms {
                let req_id = wait.req_id;
                self.keycard_wait = None;
                self.send_ctrl_response(req_id, Err(E_TIMEOUT));
            }
            return;
        };
        let (req_id, phone) = (wait.req_id, wait.phone.clone());
        self.keycard_wait = None;
        let reply = keycard_outcome(&result, &error, phone.as_deref(), bus);
        self.send_ctrl_response(req_id, reply);
    }

    /// Emit one CTRL event (`i = 0`).
    fn send_ctrl_event(&mut self, name: &str, payload: &ble_cbor::Value) {
        let event = ble_cbor::map([
            ("ev", ble_cbor::Value::Text(name.to_string())),
            ("p", payload.clone()),
        ]);
        let bytes = ble_cbor::encode(&event);
        if let Err(e) = self.mux.send(CH_CTRL, &bytes) {
            log::warn!("queueing a CTRL event failed: {e}");
        }
    }

    fn send_ctrl_response(&mut self, req_id: u32, result: Result<ble_cbor::Value, u16>) {
        let (ok, error, payload) = match result {
            Ok(value) => (true, 0u16, value),
            Err(code) => (false, code, ble_cbor::Value::Null),
        };
        let response = ble_cbor::map([
            ("i", ble_cbor::Value::U64(req_id as u64)),
            ("o", ble_cbor::Value::Bool(ok)),
            ("e", ble_cbor::Value::U64(error as u64)),
            ("p", payload),
        ]);
        let bytes = ble_cbor::encode(&response);
        if let Err(e) = self.mux.send(CH_CTRL, &bytes) {
            log::warn!("queueing a CTRL response failed: {e}");
        }
    }

    /// `session.hello`.
    fn session_hello(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
    ) -> Result<ble_cbor::Value, u16> {
        if p.u16_field("ver") != Some(PROTO_VERSION) {
            return Err(E_BAD_VERSION);
        }
        let challenge = if self.session.path == PATH_OWNER {
            let (sm, lv, bonded) = self.sec;
            if !(sm == 1 && lv >= 3 && bonded == 1) {
                log::warn!(
                    "owner HELLO without an authenticated bond (sm={sm} lv={lv} bonded={bonded}): denied"
                );
                return Err(E_DENIED);
            }
            self.session.role = mux::Role::Owner;
            self.session.scopes = SCOPE_ALL;
            None
        } else {
            self.session.role = mux::Role::Anonymous;
            self.session.scopes = 0;
            Some(Self::random32())
        };
        self.session.challenge = challenge;
        self.session.hello_received = true;
        self.session.hello_ms = self.now_ms;
        // Telemetry is installed only once the peer holds SCOPE_VIEW (bonded owner at HELLO,
        // or guest after access.redeem succeeds). Unauthenticated peers receive zero vehicle data.
        if self.session.has_scope(SCOPE_VIEW) {
            self.telemetry.install_defaults();
            let _ = self.telemetry.subscribe_bus(bus);
            self.telemetry.prime(bus);
        } else {
            self.telemetry.reset();
        }

        let mut fields = vec![
            ("ver", ble_cbor::Value::U64(PROTO_VERSION as u64)),
            (
                "path",
                ble_cbor::Value::Text(
                    if self.session.path == PATH_OWNER {
                        "owner"
                    } else {
                        "share"
                    }
                    .to_string(),
                ),
            ),
            (
                "role",
                ble_cbor::Value::Text(self.session.role.as_str().to_string()),
            ),
            ("scopes", ble_cbor::Value::U64(self.session.scopes as u64)),
            (
                "scooter",
                ble_cbor::Value::Text(self.session.scooter_id.clone()),
            ),
            ("peer", ble_cbor::Value::Text(self.session.peer.clone())),
            ("mtu", ble_cbor::Value::U64(self.session.mtu as u64)),
            (
                "max_fragment",
                ble_cbor::Value::U64(self.session.max_fragment() as u64),
            ),
            (
                "t",
                ble_cbor::Value::U64((self.epoch_source)() as u64 * 1_000),
            ),
        ];
        if let Some(challenge) = self.session.challenge {
            fields.push(("challenge", ble_cbor::Value::Bytes(challenge.to_vec())));
        }
        Ok(ble_cbor::map(fields))
    }

    fn ota_method(
        &mut self,
        method: u16,
        p: &ble_cbor::Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        // The entry point authorized this method (MANAGE, or VIEW for status).
        // Snapshot pre-install `ota` status before `ota.complete` queues
        // `update-from-file:` and switches the receiver to `Installing`.
        if method == M_OTA_COMPLETE {
            self.snapshot_ota_seen(bus);
        }
        let now = self.now_ms;
        let result = {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mux: &mut self.mux,
                dbc: &mut self.dbc_handoff,
                now_ms: now,
                bulk_busy: self.bulk.busy(),
            };
            match method {
                M_OTA_START => self.ota_tunnel.start(p, now, &mut host),
                M_OTA_COMPLETE => self.ota_tunnel.complete(p, now, &mut host),
                M_OTA_ABORT => self.ota_tunnel.abort(p, now, &mut host).map(|_| ble_cbor::map([])),
                M_OTA_STATUS => Ok(self.ota_tunnel.status()),
                M_OTA_RANGE_OPEN => self.ota_tunnel.range_open(p, now, &mut host),
                M_OTA_RANGE_REQ => self
                    .ota_tunnel
                    .range_req(p, now, &mut host)
                    .map(|_| ble_cbor::map([])),
                M_OTA_RANGE_END => self.ota_tunnel.range_end(p, now, &mut host),
                _ => Err(E_UNKNOWN_METHOD),
            }
        };
        self.flush_outbound(link);
        result
    }

    fn ltc_method(
        &mut self,
        p: &ble_cbor::Value,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        let action = p.text_field("action").ok_or(E_INVALID)?;
        let (subtype, value) = match action {
            "enable" => (S_LTC_SET, 1),
            "disable" => (S_LTC_SET, 0),
            "force-enable" => (S_LTC_FORCE_SET, 1),
            "force-disable" => (S_LTC_FORCE_SET, 0),
            "status" => (S_LTC_STATUS, 0),
            _ => return Err(E_INVALID),
        };
        self.ltc_pending = true;
        self.w_u16(link, T_LTC_CONTROL, subtype, value)
            .map_err(|_| E_UNAVAILABLE)?;
        Ok(ble_cbor::map([(
            "status",
            ble_cbor::Value::Text(self.ltc_status.clone()),
        )]))
    }

    fn time_method(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        let epoch_ms = p.u64_field("epoch_ms").ok_or(E_INVALID)?;
        let seconds = (epoch_ms / 1_000).to_string();
        let (epoch, seeded) = self.set_system_time_epoch(&seconds, link).map_err(|e| {
            log::warn!("system.time_set failed: {e}");
            E_INVALID
        })?;
        if seeded {
            Self::publish_clock_sync(bus, "ble", epoch);
        }
        Ok(ble_cbor::map([]))
    }

    fn dbc_method(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
        req_id: u32,
        link: &mut dyn NrfLink,
    ) -> Result<Option<ble_cbor::Value>, u16> {
        let action = p.text_field("action").ok_or(E_INVALID)?;
        let want_on = matches!(action, "on" | "on-wait");
        let status_value = |bus: &mut Client| {
            dbc_power_state(bus)
                .map(|(power, _)| ble_cbor::Value::Text(power))
                .unwrap_or(ble_cbor::Value::Text("unknown".into()))
        };
        match action {
            "status" => Ok(Some(ble_cbor::map([(
                "status",
                status_value(bus),
            )]))),
            "on" | "off" => {
                let item = format!("dashboard:{}", if want_on { "on" } else { "off" });
                self.bus_command(bus, "scooter:hardware", item.as_bytes())
                    .map_err(|_| E_UNAVAILABLE)?;
                Ok(Some(ble_cbor::map([("status", status_value(bus))])))
            }
            "on-wait" | "off-wait" => {
                let item = format!("dashboard:{}", if want_on { "on" } else { "off" });
                self.bus_command(bus, "scooter:hardware", item.as_bytes())
                    .map_err(|_| E_UNAVAILABLE)?;
                self.dbc_wait = Some(DbcWait {
                    req_id,
                    on: want_on,
                    deadline_ms: self.now_ms + DBC_WAIT_TIMEOUT_MS,
                    next_poll_ms: self.now_ms,
                });
                let _ = link;
                Ok(None)
            }
            _ => Err(E_INVALID),
        }
    }

    /// `access.pairing_open`: MANAGE is the entry point's verdict already;
    /// the owner path is the second precondition and the crate owns that check.
    /// One `0xB9 [ttl_s]` frame leaves on the link. No state, no event, no
    /// confirmation — the RPC answers `{}` once the write succeeded.
    fn pairing_open(
        &mut self,
        p: &ble_cbor::Value,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        scootie_access::authorize_owner_path(&self.session.principal())?;
        let ttl = p
            .u64_field("ttl_s")
            .and_then(|v| u32::try_from(v).ok())
            .filter(|t| (1..=PAIRING_WINDOW_MAX_S).contains(t))
            .ok_or(E_INVALID)?;
        let frame = usock::try_encode_frame(T_BLE_PAIRING_WINDOW, &[ttl as u8])
            .map_err(|_| E_UNAVAILABLE)?;
        link.write(&frame).map_err(|_| E_UNAVAILABLE)?;
        Ok(ble_cbor::map([]))
    }

    /// Finish a deferred `system.dbc_power` wait.
    fn poll_dbc_response(&mut self, bus: &mut Client) {
        let Some(wait) = &self.dbc_wait else {
            return;
        };
        if self.now_ms < wait.next_poll_ms {
            return;
        }
        let (req_id, on, deadline_ms) = (wait.req_id, wait.on, wait.deadline_ms);
        let Some((power, ready)) = dbc_power_state(bus) else {
            self.dbc_wait = None;
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        };
        let reached = if on {
            power == "on" && ready == "true"
        } else {
            power == "off"
        };
        if !reached && self.now_ms < deadline_ms {
            if let Some(wait) = &mut self.dbc_wait {
                wait.next_poll_ms = self.now_ms + DBC_WAIT_POLL_INTERVAL_MS;
            }
            return;
        }
        self.dbc_wait = None;
        if reached {
            let status = ble_cbor::Value::Text(if on { "on" } else { "off" }.into());
            self.send_ctrl_response(req_id, Ok(ble_cbor::map([("status", status)])));
        } else {
            self.send_ctrl_response(req_id, Err(E_TIMEOUT));
        }
    }

    /// Clear every session-scoped thing at `DISCONNECTED`/`TX_DISABLED`.
    fn end_tunnel_session(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mux: &mut self.mux,
                dbc: &mut self.dbc_handoff,
                now_ms: self.now_ms,
                bulk_busy: false,
            };
            self.ota_tunnel.disconnect(&mut host);
        }
        self.mux.on_disconnect();
        self.session.reset();
        self.telemetry.reset();
        self.bulk.disconnect();
        self.dbc_wait = None;
        if self.bulk_inhibited {
            let _ = bus.set_remove("power:inhibits", "ble-files");
            self.bulk_inhibited = false;
        }
        let _ = link;
    }

    fn random32() -> [u8; 32] {
        use std::io::Read;
        let mut out = [0u8; 32];
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut out).is_ok() {
                return out;
            }
        }
        // A share challenge only needs to be fresh per session; without
        // /dev/urandom the clock and pid still differ between sessions.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut seed = nanos ^ ((std::process::id() as u128) << 64);
        log::error!("no /dev/urandom: share challenge entropy is weak");
        for byte in out.iter_mut() {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *byte = (seed >> 64) as u8;
        }
        out
    }

    fn set_fw_status(&mut self, bus: &mut Client, status: &str) -> Result<(), String> {
        bus.state_push(
            StateKey::Ble,
            &[(
                "firmware-update-status".to_string(),
                Val::Text(status.to_string()),
            )],
        )
        .map(|_| ())
    }

    /// Test/diagnostic access to the share store (revoke a live session).
    pub fn shares_mut(&mut self) -> &mut GrantStore {
        &mut self.shares
    }

    /// The BULK file sessions.
    pub fn bulk(&self) -> &Bulk {
        &self.bulk
    }

    /// The tunnel mux (window/credit state).
    pub fn mux(&self) -> &Mux {
        &self.mux
    }

    /// The current phone session.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Test seam: construct the session shape HELLO cannot produce (e.g. an
    /// owner role on the share path) so a path precondition is provable.
    #[doc(hidden)]
    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    /// `LINK_CAPS & 0x10` was seen; the tunnel may carry traffic.
    pub fn tunnel_ready(&self) -> bool {
        self.tunnel_ready
    }

    /// Replace the DFU process runner; tests script the tool's outcomes.
    #[doc(hidden)]
    pub fn set_firmware_runner(&mut self, runner: Box<dyn Runner>) {
        self.fw_runner = runner;
    }

    /// Make the updater's waits advance the service clock without sleeping.
    /// The board uses real waits (a reboot really takes 20 s).
    #[doc(hidden)]
    pub fn set_virtual_firmware_sleeps(&mut self) {
        self.fw_real_sleeps = false;
    }

    /// Replace the bootloader SLIP probe run at startup.
    #[doc(hidden)]
    pub fn set_bootloader_probe(
        &mut self,
        probe: impl FnMut(&mut dyn NrfLink) -> Result<u32, String> + 'static,
    ) {
        self.bootloader_probe = Some(Box::new(probe));
    }

    /// Replace the NTP trust probe (`chronyc tracking`); tests disable or
    /// script it so host `chronyd` state never leaks into deterministic runs.
    #[doc(hidden)]
    pub fn set_ntp_probe(&mut self, probe: impl FnMut() -> bool + 'static) {
        self.ntp_probe = Box::new(probe);
    }

    fn version_mdb(&mut self, bus: &mut Client) -> Option<String> {
        let h = bus.state_get(StateKey::VersionMdb).ok()?;
        h.get("version")
            .or_else(|| h.get("version_id"))
            .map(|v| v.to_string())
            .filter(|v| !v.is_empty())
    }

    /// Send the BLE firmware version request (the 2-minute check-in) and the
    /// host-session capability handshake in one frame.
    fn w_host_session(&mut self, link: &mut dyn NrfLink, nonce: i32) -> Result<(), String> {
        let payload = cbor::encode_entries(
            T_BLE_VERSION,
            &[
                (S_BLE_VERSION_REQUEST, Value::U64(0)),
                (
                    S_BLE_VERSION_HOST_SESSION,
                    Value::Array(vec![
                        Value::I64(HOST_SESSION_PROTOCOL_VERSION as i64),
                        Value::I64(HOST_CAP_EXTERNAL_TEMPERATURE as i64),
                        Value::I64(nonce as i64),
                    ]),
                ),
            ],
        );
        let frame =
            usock::try_encode_frame(T_BLE_VERSION as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    fn w_u16(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: u16,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::U64(v as u64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    fn w_i32(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: i32,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::I64(v as i64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    /// A 64-bit integer frame (epoch seconds do not fit a `u16`).
    fn w_u64_epoch(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: i64,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::U64(v as u64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    fn w_text(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: &str,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::Text(v.to_string()));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }
}

/// Clear every component's published `ota.range-*` fields on the bus.
fn clear_published_range_capability(bus: &mut Client) {
    let fields: Vec<(String, Val)> = [ota::Component::Mdb, ota::Component::Dbc]
        .into_iter()
        .flat_map(|component| ota::handoff::range_capability_fields(component, None))
        .collect();
    if let Err(e) = bus.state_push(StateKey::Ota, &fields) {
        log::warn!("OTA: clearing the range capability failed: {e}");
    }
}

fn is_owned_inhibitor(member: &str) -> bool {
    OWNED_INHIBITOR_PREFIXES.iter().any(|&base| {
        member == base
            || member
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with(':'))
    })
}

/// Remove every `ble-files`, `ble-ota`, and `ble-dfu` member (including any
/// `:delay` / `:suspend-only` / `:block` variants) from `power:inhibits`.
fn clear_owned_inhibitors(bus: &mut Client) {
    if let Ok(members) = bus.set_all("power:inhibits") {
        for member in members {
            if is_owned_inhibitor(&member) {
                let _ = bus.set_remove("power:inhibits", &member);
            }
        }
    } else {
        for base in OWNED_INHIBITOR_PREFIXES {
            let _ = bus.set_remove("power:inhibits", base);
        }
    }
}

fn wakeup_seq_from_hash(hash: &Hash) -> Option<u64> {
    hash.get("wakeup-seq")
        .and_then(|v| v.to_string().parse::<u64>().ok())
        .filter(|&seq| seq > 0)
}

/// The bus side of the OTA receiver: status/progress go out as CTRL events,
/// the install handoff is the existing update-service queue.
struct TunnelHost<'a> {
    bus: &'a mut Client,
    mux: &'a mut Mux,
    dbc: &'a mut Handoff,
    now_ms: u64,
    bulk_busy: bool,
}

impl ota::Host for TunnelHost<'_> {
    fn send_status(&mut self, payload: &[u8]) {
        // The mux's reliable channel replaces the wire ACK frames; forward
        // `OP_INSTALL_PROGRESS` (`[0x84, phase, pct, msg_len, msg...]`) as
        // `ota.progress` CTRL events so the app sees live install percentage,
        // `pending_reboot`, `success`, and failure messages in real time.
        if payload.len() >= 4 && payload[0] == ota::types::OP_INSTALL_PROGRESS {
            let phase = match payload[1] {
                ota::types::PHASE_VERIFYING => "verifying",
                ota::types::PHASE_INSTALLING => "installing",
                ota::types::PHASE_PENDING_REBOOT => "pending_reboot",
                ota::types::PHASE_SUCCESS => "success",
                ota::types::PHASE_FAILURE => "failure",
                ota::types::PHASE_IDLE => return, // `publish_status("idle")` already emits idle
                _ => return,
            };
            let pct = u64::from(payload[2].min(100));
            let msg_len = usize::from(payload[3]).min(payload.len().saturating_sub(4));
            let detail = std::str::from_utf8(&payload[4..4 + msg_len])
                .unwrap_or("")
                .to_string();
            let event = crate::ble_cbor::map([
                ("phase", crate::ble_cbor::Value::Text(phase.into())),
                ("pct", crate::ble_cbor::Value::U64(pct)),
                ("detail", crate::ble_cbor::Value::Text(detail)),
            ]);
            self.send_event("ota.progress", &event);
        }
    }

    fn set_inhibitor(&mut self) {
        let _ = self.bus.set_add("power:inhibits", INHIBITOR_ID);
    }

    fn clear_inhibitor(&mut self) {
        let _ = self.bus.set_remove("power:inhibits", INHIBITOR_ID);
    }

    fn installed_version(&mut self, component: ota::Component) -> String {
        let (key, field) = match component {
            ota::Component::Mdb => (StateKey::VersionMdb, "version_id"),
            ota::Component::Dbc => (StateKey::VersionDbc, "version_id"),
            ota::Component::Nrf => (StateKey::System, "nrf-fw-version"),
        };
        self.bus
            .state_get(key)
            .ok()
            .and_then(|h| {
                h.get(field)
                    .or_else(|| h.get("version"))
                    .map(|v| v.to_string())
            })
            .unwrap_or_default()
    }

    fn supports_component(&mut self, _component: ota::Component) -> bool {
        true
    }

    fn install(&mut self, component: ota::Component, path: &Path) -> Result<(), String> {
        match component {
            ota::Component::Mdb => {
                let mut installer = QueueInstaller { bus: self.bus };
                installer.install(component, path)
            }
            // The DBC is a separate board: claim its update lock and transfer
            // the bundle from the handoff's worker thread.
            ota::Component::Dbc => self.dbc.start(self.bus, self.now_ms, path),
            // The nRF zip was streamed to staging: hand it to the serial
            // updater on the next tick, outside this callback.
            ota::Component::Nrf => self
                .bus
                .queue_send(
                    Q_BLUETOOTH,
                    format!("firmware-update-file:{}", path.display()).as_bytes(),
                )
                .map_err(|e| e.to_string()),
        }
    }

    fn install_error(&mut self, component: ota::Component) -> Option<String> {
        self.bus.state_get(StateKey::Ota).ok().and_then(|h| {
            let name = component.name();
            h.get(&format!("error-message:{name}"))
                .or_else(|| h.get(&format!("error:{name}")))
                .map(|v| v.to_string())
                .filter(|v| !v.is_empty())
        })
    }

    fn publish_status(&mut self, status: &ota::Status) {
        let _ = self.bus.state_push(
            StateKey::OtaBle,
            &[
                ("state".to_string(), Val::Text(status.state.to_string())),
                (
                    "received-bytes".to_string(),
                    Val::Text(status.received_bytes.to_string()),
                ),
                (
                    "total-bytes".to_string(),
                    Val::Text(status.total_bytes.to_string()),
                ),
            ],
        );
        // Install progress is a CTRL event, not a telemetry signal.
        let pct = status
            .received_bytes
            .saturating_mul(100)
            .checked_div(status.total_bytes)
            .unwrap_or(0)
            .min(100);
        let payload = crate::ble_cbor::map([
            ("phase", crate::ble_cbor::Value::Text(status.state.into())),
            ("pct", crate::ble_cbor::Value::U64(pct)),
            (
                "detail",
                crate::ble_cbor::Value::Text(
                    status.component.unwrap_or("").to_string(),
                ),
            ),
        ]);
        self.send_event("ota.progress", &payload);
    }

    fn file_transfer_busy(&mut self) -> bool {
        self.bulk_busy
    }

    fn publish_range_session(
        &mut self,
        component: ota::Component,
        session: Option<&ota::RangeOpen>,
    ) {
        let fields = ota::handoff::range_capability_fields(component, session);
        let pushed: Vec<(String, Val)> = fields;
        if !pushed.is_empty() {
            let _ = self.bus.state_push(StateKey::Ota, &pushed);
        }
        if session.is_none() {
            // Drain any leftover requests from a failed/aborted session so the
            // next delta install never inherits stale `range-req` entries.
            let req_queue = ota::handoff::range_req_queue(component);
            for _ in 0..512 {
                match self.bus.queue_receive(&req_queue, 1) {
                    Ok(Some(_)) => continue,
                    _ => break,
                }
            }
        }
    }

    fn range_stats(&mut self, component: ota::Component) -> (u64, u64) {
        let Ok(hash) = self.bus.state_get(StateKey::Ota) else {
            return (0, 0);
        };
        let name = component.name();
        let parse = |field: &str| -> u64 {
            hash.get(&format!("{field}:{name}"))
                .and_then(|v| v.to_string().parse::<u64>().ok())
                .unwrap_or(0)
        };
        (parse("fetched"), parse("reused"))
    }

    fn notify_range(&mut self, component: ota::Component, request: &str) {
        let queue = format!("scooter:update:{}", component.name());
        let _ = self.bus.queue_send(&queue, request.as_bytes());
    }

    fn range_data(&mut self, component: ota::Component, offset: u64, data: &[u8]) {
        // update-service's loopback range server consumes `[offset:u64][bytes]`.
        let queue = ota::handoff::range_data_queue(component);
        let mut record = Vec::with_capacity(8 + data.len());
        record.extend_from_slice(&offset.to_le_bytes());
        record.extend_from_slice(data);
        if let Err(e) = self.bus.queue_send(&queue, &record) {
            log::debug!("OTA: range data to {queue} failed: {e}");
        }
    }

    fn clear_range_capability(&mut self) {
        let _ = self.bus.state_push(
            StateKey::Ota,
            &[
                ("range-session:mdb".to_string(), Val::Text(String::new())),
                ("range-session:dbc".to_string(), Val::Text(String::new())),
            ],
        );
    }
}

impl TunnelHost<'_> {
    fn send_event(&mut self, name: &str, payload: &crate::ble_cbor::Value) {
        let event = crate::ble_cbor::map([
            ("ev", crate::ble_cbor::Value::Text(name.to_string())),
            ("p", payload.clone()),
        ]);
        let bytes = crate::ble_cbor::encode(&event);
        let _ = self.mux.send(CH_CTRL, &bytes);
    }
}

struct ServiceDfuBus<'a> {
    bus: &'a mut Client,
}

impl DfuBus for ServiceDfuBus<'_> {
    fn set_status(&mut self, status: &str) {
        if let Err(e) = self.bus.state_push(
            StateKey::Ble,
            &[(
                "firmware-update-status".to_string(),
                Val::Text(status.to_string()),
            )],
        ) {
            log::warn!("publishing firmware-update-status failed: {e}");
        }
    }

    fn set_inhibitor(&mut self, record: &InhibitRecord) {
        log::info!("setting power inhibitor {}: {}", record.id, record.why);
        if let Err(e) = self.bus.set_add("power:inhibits", &record.id) {
            log::warn!("setting the DFU power inhibitor failed: {e}");
        }
    }

    fn clear_inhibitor(&mut self) {
        if let Err(e) = self
            .bus
            .set_remove("power:inhibits", crate::firmware_update::INHIBIT_ID)
        {
            log::warn!("removing the DFU power inhibitor failed: {e}");
        }
    }

    fn power_state(&mut self) -> Result<String, String> {
        let hash = self.bus.state_get(StateKey::PowerManager)?;
        Ok(hash.get("state").map(|v| v.to_string()).unwrap_or_default())
    }

    fn raise_fault(&mut self, message: &str) {
        let code = crate::firmware_update::FAULT_FIRMWARE_UPDATE.to_string();
        if let Err(e) = self
            .bus
            .fault_raise(crate::firmware_update::FAULT_GROUP, &code, message)
        {
            log::warn!("raising the firmware-update fault failed: {e}");
        }
    }

    fn clear_fault(&mut self) {
        let code = crate::firmware_update::FAULT_FIRMWARE_UPDATE.to_string();
        if let Err(e) = self
            .bus
            .fault_clear(crate::firmware_update::FAULT_GROUP, &code)
        {
            log::warn!("clearing the firmware-update fault failed: {e}");
        }
    }
}

/// The DFU updater's exclusive UART ownership over the service link.
struct ServiceLinkControl<'a> {
    manager: &'a mut LinkManager,
    wire: &'a mut dyn NrfLink,
    reconnected: bool,
}

impl LinkControl for ServiceLinkControl<'_> {
    fn suspend(&mut self) {
        self.manager.suspend();
    }

    fn ensure_baud(&mut self, baud: u32) -> Result<(), String> {
        // The bootloader only speaks 115200; retune the wire directly while
        // the manager is suspended. A later reconnect resets manager state.
        self.wire
            .reopen_at_baud(baud)
            .map_err(|e| format!("retuning the port to {baud}: {e}"))
    }

    fn stop_data_stream(&mut self) -> Result<(), String> {
        let payload = cbor::encode(T_DATA_STREAM, S_DATA_STREAM_ENABLE, &Value::U64(0));
        let frame =
            usock::try_encode_frame(T_DATA_STREAM as u8, &payload).map_err(|e| e.to_string())?;
        self.wire.write(&frame).map_err(|e| e.to_string())
    }

    fn stop_subscriptions(&mut self) {
        // The bus client is owned by the run loop; a synchronous flash simply
        // stops consuming it, so there is nothing to unsubscribe here.
    }

    fn close(&mut self) -> Result<(), String> {
        self.wire.close();
        Ok(())
    }

    fn reconnect(&mut self) -> Result<(), String> {
        self.manager.resume();
        // Clear the suspended negotiation and return the manager's bookkeeping
        // to the boot rate; the caller re-initialises and renegotiates.
        self.manager.downshift_for_suspend(self.wire);
        self.wire
            .reopen_at_baud(LINK_BAUD_DEFAULT)
            .map_err(|e| format!("reopening the port: {e}"))?;
        self.reconnected = true;
        Ok(())
    }

    fn subscribe(&mut self) {
        // The run loop resumes pumping; no subscription list to restore.
    }

    fn probe_bootloader_version(&mut self, timeout_ms: u64) -> Result<u32, String> {
        self.wire.probe_bootloader_version(timeout_ms)
    }
}

/// The updater's waits: real sleeps on the board, virtual clock steps in tests.
struct ServiceClock<'a> {
    now_ms: &'a mut u64,
    real: bool,
}

impl FwClock for ServiceClock<'_> {
    fn sleep_ms(&mut self, ms: u64) {
        *self.now_ms = self.now_ms.saturating_add(ms);
        if self.real {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

// ------------------------------------------------------------------ vocab

/// A user-named `firmware-update-file:` path must be a readable regular file
/// before the DFU tool touches the serial link. `None` means it is usable.
fn firmware_file_problem(path: &Path) -> Option<String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return Some(format!("cannot stat: {e}")),
    };
    if !meta.is_file() {
        return Some("not a regular file".to_string());
    }
    match std::fs::File::open(path) {
        Ok(_) => None,
        Err(e) => Some(format!("cannot open: {e}")),
    }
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

/// Field name and wire text for one control-board battery sub-type. `None`
/// means the value has the wrong type or the sub-type carries no field.
fn cbb_field(relative: u16, value: &Value) -> Option<(&'static str, String)> {
    let int = |v: i64| Some(v.to_string());
    match relative {
        S_CBB_CHARGE => value
            .as_i64()
            .map(|v| v.min(100))
            .and_then(int)
            .map(|t| ("charge", t)),
        S_CBB_CURRENT => value.as_i64().and_then(int).map(|t| ("current", t)),
        S_CBB_REMAINING_CAPACITY => value
            .as_i64()
            .and_then(int)
            .map(|t| ("remaining-capacity", t)),
        S_CBB_FULL_CAPACITY => value.as_i64().and_then(int).map(|t| ("full-capacity", t)),
        S_CBB_CELL_VOLTAGE => value.as_i64().and_then(int).map(|t| ("cell-voltage", t)),
        S_CBB_TEMPERATURE => value.as_i64().and_then(int).map(|t| ("temperature", t)),
        S_CBB_CYCLE_COUNT => value.as_i64().and_then(int).map(|t| ("cycle-count", t)),
        S_CBB_TIME_TO_EMPTY => value.as_i64().and_then(int).map(|t| ("time-to-empty", t)),
        S_CBB_TIME_TO_FULL => value.as_i64().and_then(int).map(|t| ("time-to-full", t)),
        S_CBB_STATE_OF_HEALTH => value.as_i64().and_then(int).map(|t| ("state-of-health", t)),
        S_CBB_UNIQUE_ID => value.as_text().map(|t| ("unique-id", t)),
        S_CBB_SERIAL_NUMBER => value.as_text().map(|t| ("serial-number", t)),
        S_CBB_PART_NUMBER => match value.as_i64() {
            Some(5) => Some(("part-number", "MAX17301".to_string())),
            Some(6) => Some(("part-number", "MAX17302".to_string())),
            Some(7) => Some(("part-number", "MAX17303".to_string())),
            Some(v) => Some(("part-number", format!("MAX1730X ({v})"))),
            None => value.as_text().map(|t| ("part-number", t)),
        },
        S_CBB_PRESENT => value.as_i64().map(|v| ("present", (v != 0).to_string())),
        S_CBB_CHARGE_STATUS => value.as_i64().map(|v| {
            let status = match v {
                0 => "not-charging",
                1 => "charging",
                _ => "unknown",
            };
            ("charge-status", status.to_string())
        }),
        _ => None,
    }
}

/// Retained-clock values further ahead than this are corruption, not a long
/// parking interval. The bound is five calendar years ahead (Go `AddDate(5,0,0)`),
/// so it moves with leap days instead of assuming 365 days.
fn rtc_holdover_limit(now: i64) -> i64 {
    crate::calendar::add_years(now, RTC_MAX_HOLDOVER_YEARS as i64)
}

/// `chronyc tracking` is bounded: a wedged client must not stall the run loop.
pub const NTP_QUERY_TIMEOUT_MS: u64 = 2_000;

/// `chronyc tracking`: the clock is trusted only on `Leap status: Normal`
/// with a real reference (no loopback / `7F` pseudo-reference).
fn ntp_trusted() -> bool {
    ntp_trusted_with("chronyc", Duration::from_millis(NTP_QUERY_TIMEOUT_MS))
}

/// Run `<program> tracking` with a hard deadline and parse its output.
#[doc(hidden)]
pub fn ntp_trusted_with(program: &str, timeout: Duration) -> bool {
    let Some(stdout) = tracking_output(program, timeout) else {
        return false;
    };
    let (ref_id, leap) = parse_ntp_tracking(&stdout);
    leap == "Normal" && !pseudo_ntp_reference(&ref_id)
}

/// Poll the child until it exits; kill it once `timeout` elapses.
fn tracking_output(program: &str, timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .arg("tracking")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return Some(out);
            }
            Ok(None) if Instant::now() >= deadline => {
                log::warn!(
                    "{program} tracking timed out after {} ms",
                    timeout.as_millis()
                );
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                log::warn!("{program} tracking failed: {e}");
                return None;
            }
        }
    }
}

/// The `Reference ID` and `Leap status` lines of `chronyc tracking`.
#[doc(hidden)]
pub fn parse_ntp_tracking(out: &str) -> (String, String) {
    let mut ref_id = String::new();
    let mut leap = String::new();
    for line in out.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Reference ID" => {
                if let Some(field) = value.split_whitespace().next() {
                    ref_id = field.to_string();
                }
            }
            "Leap status" => leap = value.trim().to_string(),
            _ => {}
        }
    }
    (ref_id, leap)
}

/// `pseudoNTPReference`: an empty, loopback or `7F`-prefixed reference says
/// the clock is not synchronised to a real server.
#[doc(hidden)]
pub fn pseudo_ntp_reference(ref_id: &str) -> bool {
    let ref_id = ref_id.trim();
    if ref_id.is_empty() {
        return true;
    }
    if ref_id.contains('.') {
        if let Ok(ip) = ref_id.parse::<std::net::IpAddr>() {
            return ip.is_loopback();
        }
    }
    ref_id.starts_with("7F")
}

/// A fresh non-zero request token; zero is reserved for "no request".
fn new_rtc_token() -> u64 {
    use std::io::Read;
    let mut raw = [0u8; 8];
    let token = std::fs::File::open("/dev/urandom")
        .ok()
        .and_then(|mut f| f.read_exact(&mut raw).ok().map(|_| u64::from_le_bytes(raw)));
    match token {
        Some(0) | None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            .max(1),
        Some(token) => token,
    }
}

fn set_system_clock(epoch: i64) -> Result<(), String> {
    let ts = libc::timespec {
        tv_sec: epoch as libc::time_t,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_REALTIME with a fully initialised timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Atomically advance the on-disk synthetic clock stamp (`/data/scootie/hwclock`)
/// when its parent directory exists and `epoch` is strictly newer than any
/// previously persisted value. Matches `/usr/bin/scootie-hwclock save`.
fn persist_hwclock_stamp(path: &std::path::Path, epoch: i64) -> Result<(), String> {
    if epoch <= 0 {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !parent.is_dir() {
        return Ok(());
    }
    if let Ok(existing) = std::fs::read_to_string(path) {
        if let Ok(prev) = existing.trim().parse::<i64>() {
            if epoch <= prev {
                return Ok(());
            }
        }
    }
    let tmp = parent.join(format!(
        ".hwclock.{}.{}.tmp",
        std::process::id(),
        epoch
    ));
    std::fs::write(&tmp, format!("{epoch}\n")).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Map a battery state string onto the nRF wire integer.
fn battery_state_to_int(state: &str) -> u16 {
    match state {
        "asleep" => BATTERY_ASLEEP,
        "idle" => BATTERY_IDLE,
        "active" => BATTERY_ACTIVE,
        _ => BATTERY_UNKNOWN,
    }
}

/// `vehicleStateToInt`: `None` means the string is unrecognized and the BLE side
/// keeps its previous value rather than showing a misleading default.
fn vehicle_state_to_int(state: &str) -> Option<u16> {
    match state {
        "stand-by" => Some(0),
        "parked"
        | "hop-on-learning"
        | "waiting-handlebar"
        | "waiting-seatbox"
        | "waiting-hibernation"
        | "waiting-hibernation-advanced"
        | "waiting-hibernation-seatbox"
        | "waiting-hibernation-confirm" => Some(1),
        "ready-to-drive" => Some(2),
        "shutting-down" => Some(3),
        // Kept although no producer emits it: the
        // wire numbering reserves slot 4 for `updating` even though the state
        // is never entered, and the BLE side's numbering must not diverge from
        // that contract.
        "updating" => Some(4),
        "hop-on" => Some(6),
        _ => None,
    }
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

/// `dbcPowerState`: the dashboard power rail and its readiness, normalised.
fn dbc_power_state(bus: &mut Client) -> Option<(String, String)> {
    let vehicle = bus.state_get(StateKey::Vehicle).ok()?;
    let power = match vehicle.get("dashboard:power").map(|v| v.to_string()).as_deref() {
        Some("on") => "on",
        Some("off") => "off",
        _ => "unknown",
    };
    let dashboard = bus.state_get(StateKey::Dashboard).ok()?;
    let ready = match dashboard.get("ready").map(|v| v.to_string()).as_deref() {
        Some("true") => "true",
        Some("false") => "false",
        _ => "unknown",
    };
    Some((power.to_string(), ready.to_string()))
}

/// The driver's result becomes the reply: `o=true` only for a real
/// success, the closest wire code for its `error:*`, and never a silent pass.
/// A phone removal additionally has to be visible as gone from the phone list
/// the driver publishes; `ok` alone does not prove which key went.
fn keycard_outcome(
    result: &str,
    error: &str,
    phone: Option<&str>,
    bus: &mut Client,
) -> Result<ble_cbor::Value, u16> {
    if !error.is_empty() || result.starts_with("error") {
        let code = if error.is_empty() { result } else { error };
        return Err(keycard_error_code(code));
    }
    if result != "ok" {
        return Err(E_INTERNAL);
    }
    let Some(fingerprint) = phone else {
        return Ok(ble_cbor::map([]));
    };
    // The driver's `ok` is not the answer by itself: the phone app is told a
    // removal only once `keycard.phone-keys` was read and positively lacks
    // this fingerprint. A read that failed proves nothing, and the old
    // `unwrap_or_default` turned an unreadable list into a vacuous "gone".
    let phones = bus.state_get(StateKey::Settings).map_err(|error| {
        log::warn!("keycard said ok but the phone-key list is unreadable: {error}");
        confirm_read_error_code(&error)
    })?;
    if phones
        .get("keycard.phone-keys")
        .map(|v| v.to_string())
        .unwrap_or_default()
        .split(',')
        .any(|item| item.trim().eq_ignore_ascii_case(fingerprint))
    {
        log::warn!("keycard said ok but {fingerprint} is still authorized");
        return Err(E_INTERNAL);
    }
    Ok(ble_cbor::map([]))
}

/// A settings read that cannot confirm a removal: a read that ran out of time
/// is a timeout, anything else is an unknown failure. Never `ok`.
fn confirm_read_error_code(error: &str) -> u16 {
    if Client::is_timeout(error) {
        E_TIMEOUT
    } else {
        E_INTERNAL
    }
}

/// The driver's own error codes narrowed onto the wire error set; its prose
/// cannot cross, so the closest code is the reply.
fn keycard_error_code(code: &str) -> u16 {
    match code {
        "not-found" => E_NOT_FOUND,
        "already-authorized" | "already-registered" | "last-credential" => E_CONFLICT,
        // A command the driver does not know means the two wire names drifted.
        "unknown-command" => {
            log::warn!("keycard driver rejected a command this service sent");
            E_INTERNAL
        }
        "save-failed" => E_INTERNAL,
        _ => E_INVALID,
    }
}

#[cfg(test)]
mod confirm_read_tests {
    use super::*;

    #[test]
    fn a_confirm_read_that_ran_out_of_time_answers_timeout() {
        assert_eq!(confirm_read_error_code("broker exchange timed out"), E_TIMEOUT);
        assert_eq!(confirm_read_error_code("broker work budget exhausted"), E_TIMEOUT);
    }

    #[test]
    fn any_other_failed_confirm_read_answers_an_unknown_failure() {
        assert_eq!(confirm_read_error_code("settings not ready"), E_INTERNAL);
        assert_eq!(confirm_read_error_code("broker closed the connection"), E_INTERNAL);
    }
}
