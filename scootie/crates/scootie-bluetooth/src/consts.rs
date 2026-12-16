//! The wire vocabulary of the nRF52 USOCK protocol and the bus handles the
//! service uses. The values mirror the protocol the firmware speaks, so a
//! scenario and its expected trace compare one-to-one.

// ------------------------------------------------------------------ USOCK framing

/// Frame sync bytes.
pub const SYNC1: u8 = 0xF6;
pub const SYNC2: u8 = 0xD9;
/// Maximum payload the nRF firmware accepts per frame.
pub const MAX_PAYLOAD: usize = 512;

// ------------------------------------------------------------------ message types

pub const T_BATTERY: u16 = 0x00E0;
/// Control-board pack telemetry from the MAX1730X fuel gauge.
pub const T_BATTERY_INFO: u16 = 0x0060;
/// Auxiliary (lighting/siren) battery telemetry.
pub const T_AUX_BATTERY: u16 = 0x0040;
/// Retained wall clock, USOCK only: get / set / request token.
pub const T_RTC: u16 = 0xA0C0;
pub const T_DATA_STREAM: u16 = 0x00C0;
pub const T_VEHICLE_STATE: u16 = 0x0020;
pub const T_POWER_MANAGEMENT: u16 = 0x0800;
/// Power-mux state: a single relative key carrying 0 (aux) or 1 (cb).
pub const T_POWER_MUX: u16 = 0x0100;
/// Hibernation request sent under its own outer id, with the same key inside.
pub const T_PM_HIBERNATION_REQUEST: u16 = T_POWER_MANAGEMENT + S_PM_HIBERNATION_REQUEST;
pub const T_ACCELEROMETER: u16 = 0x0200;
pub const T_ALARM: u16 = 0x0220;
pub const T_SCOOTER_INFO: u16 = 0xA040;
pub const T_BLE_VERSION: u16 = 0xA000;
pub const T_BLE_PARAM: u16 = 0xA080;
pub const T_BLE_COMMAND: u16 = 0xAA00;
pub const T_BLE_DEBUG: u16 = 0xA020;
/// LTC control request.
pub const T_LTC_CONTROL: u16 = 0x0120;
/// USOCK link management.
pub const T_LINK: u16 = 0xA0A0;

// ------------------------------------------------------------------ sub-types

pub const S_DATA_STREAM_ENABLE: u16 = 1;
pub const S_DATA_STREAM_SYNC: u16 = 2;

pub const S_VEHICLE_STATE: u16 = 1;
pub const S_VEHICLE_SEATBOX: u16 = 2;
pub const S_VEHICLE_HANDLEBAR: u16 = 3;
/// External temperature in tenths of a degree Celsius.
pub const S_VEHICLE_TEMPERATURE: u16 = 4;

pub const S_PM_STATE: u16 = 1;
pub const S_PM_POWER_REQUEST: u16 = 2;
pub const S_PM_HIBERNATION_REQUEST: u16 = 3;
pub const S_PM_REBOOT_REQUEST: u16 = 4;
pub const S_PM_WAKE_TIMER_SET: u16 = 5;

pub const S_ACCEL_WAKE_SUSPEND: u16 = 1;
pub const S_ACCEL_WAKE_HIBERNATION: u16 = 2;

pub const S_ALARM_STATUS: u16 = 1;
pub const S_ALARM_LAST_TRIGGER: u16 = 2;
pub const S_ALARM_MOTION_ARMED: u16 = 4;

pub const S_INFO_SOFTWARE_VERSION: u16 = 1;
pub const S_INFO_MILEAGE: u16 = 2;
/// Epoch-seconds string set by the phone.
pub const S_INFO_SYSTEM_TIME: u16 = 3;
/// Navigation-active flag.
pub const S_INFO_NAVIGATION_ACTIVE: u16 = 4;

pub const S_BLE_VERSION_STRING: u16 = 1;
pub const S_BLE_VERSION_REQUEST: u16 = 2;
/// Host-session negotiation carried in the version request frame.
pub const S_BLE_VERSION_HOST_SESSION: u16 = 3;

/// Host-session protocol version.
pub const HOST_SESSION_PROTOCOL_VERSION: i32 = 1;
/// The only optional host capability: stream external temperature.
pub const HOST_CAP_EXTERNAL_TEMPERATURE: i32 = 1 << 0;
/// How long the ACK is accepted after the request was written.
pub const HOST_SESSION_ACK_TIMEOUT_MS: u64 = 300;

pub const S_BLE_PARAM_MAC: u16 = 1;
pub const S_BLE_PIN_DISPLAY: u16 = 2;
pub const S_BLE_PIN_REMOVE: u16 = 3;
pub const S_BLE_STATUS: u16 = 4;

/// LTC control set / force-set / status sub-types.
pub const S_LTC_SET: u16 = 1;
pub const S_LTC_FORCE_SET: u16 = 2;
pub const S_LTC_STATUS: u16 = 3;

/// Link-management sub-types relative to [`T_LINK`].
pub const S_LINK_CAPS: u16 = 1;
pub const S_LINK_BAUD_SET: u16 = 2;
pub const S_LINK_PING: u16 = 3;
pub const S_LINK_STATS: u16 = 4;
/// Link capability: 1 Mbaud.
pub const LINK_CAP_BAUD_1M: u32 = 0x01;

pub const S_DEBUG_RESET_ACK: u16 = 3;

/// Reset-info key: `T_BLE_DEBUG + 1` (`0xA021`).
pub const S_DEBUG_RESET_INFO: u16 = T_BLE_DEBUG + 1;

/// Battery slot bases and their relative sub-types.
pub const S_BAT_SLOT0_STATE: u16 = 2;
pub const S_BAT_SLOT1_STATE: u16 = 14;
pub const S_BAT_SLOT0_PRESENT: u16 = 3;
pub const S_BAT_SLOT1_PRESENT: u16 = 15;
pub const S_BAT_SLOT0_CYCLES: u16 = 6;
pub const S_BAT_SLOT1_CYCLES: u16 = 18;
pub const S_BAT_SLOT0_CHARGE: u16 = 9;
pub const S_BAT_SLOT1_CHARGE: u16 = 21;

/// Aux-battery sub-types relative to [`T_AUX_BATTERY`].
pub const S_AUX_VOLTAGE: u16 = 1;
pub const S_AUX_CHARGER_STATUS: u16 = 3;
pub const S_AUX_CHARGE: u16 = 4;

/// Control-board battery sub-types relative to [`T_BATTERY_INFO`].
pub const S_CBB_CHARGE: u16 = 1;
pub const S_CBB_CURRENT: u16 = 2;
pub const S_CBB_REMAINING_CAPACITY: u16 = 3;
pub const S_CBB_FULL_CAPACITY: u16 = 4;
pub const S_CBB_CELL_VOLTAGE: u16 = 5;
pub const S_CBB_TEMPERATURE: u16 = 6;
pub const S_CBB_CYCLE_COUNT: u16 = 7;
pub const S_CBB_STATUS: u16 = 8;
pub const S_CBB_TIME_TO_EMPTY: u16 = 9;
pub const S_CBB_TIME_TO_FULL: u16 = 10;
pub const S_CBB_PROTECTION_STATUS: u16 = 11;
pub const S_CBB_STATE_OF_HEALTH: u16 = 12;
pub const S_CBB_UNIQUE_ID: u16 = 13;
pub const S_CBB_SERIAL_NUMBER: u16 = 14;
pub const S_CBB_BATT_STATUS: u16 = 15;
pub const S_CBB_PART_NUMBER: u16 = 16;
pub const S_CBB_PRESENT: u16 = 17;
pub const S_CBB_CHARGE_STATUS: u16 = 18;

/// MAX1730X status-alert bits (sub-type 8).
pub const CBB_STATUS_CURR_MIN: u64 = 1 << 2;
pub const CBB_STATUS_CURR_MAX: u64 = 1 << 6;
pub const CBB_STATUS_VOLT_MIN: u64 = 1 << 8;
pub const CBB_STATUS_VOLT_MAX: u64 = 1 << 12;
pub const CBB_STATUS_TEMP_MIN: u64 = 1 << 9;
pub const CBB_STATUS_TEMP_MAX: u64 = 1 << 13;
pub const CBB_STATUS_SOC_MIN: u64 = 1 << 10;
pub const CBB_STATUS_SOC_MAX: u64 = 1 << 14;

/// MAX1730X protection-status bits (sub-type 11).
pub const CBB_PROT_ODCP: u64 = 1 << 2;
pub const CBB_PROT_UVP: u64 = 1 << 3;
pub const CBB_PROT_TOOHOTD: u64 = 1 << 4;
pub const CBB_PROT_DIEHOT: u64 = 1 << 5;
pub const CBB_PROT_TOOCOLDC: u64 = 1 << 12;
pub const CBB_PROT_OVP: u64 = 1 << 11;
pub const CBB_PROT_OCCP: u64 = 1 << 10;
pub const CBB_PROT_QOVFLW: u64 = 1 << 9;
pub const CBB_PROT_TOOHOTC: u64 = 1 << 14;
pub const CBB_PROT_FULL: u64 = 1 << 13;

/// MAX1730X battery-status bits (sub-type 15).
pub const CBB_BATT_CHG_FET_FAIL: u64 = 1 << 12;
pub const CBB_BATT_DISCHG_FET_FAIL: u64 = 1 << 11;
pub const CBB_BATT_FET_FAIL_OPEN: u64 = 1 << 10;

/// RTC sub-types relative to [`T_RTC`].
pub const S_RTC_GET: u16 = 1;
pub const S_RTC_SET: u16 = 2;
/// Random request token echoed in the get reply.
pub const S_RTC_TOKEN: u16 = 3;
/// How long a get reply is accepted after the request was written.
pub const RTC_RESPONSE_WINDOW_MS: u64 = 2_000;
/// Earliest epoch accepted from the retained clock: 2024-01-01T00:00:00Z.
pub const RTC_PLAUSIBLE_FROM: i64 = 1_704_067_200;
/// Retained-clock values further ahead than this are treated as corruption.
pub const RTC_MAX_HOLDOVER_YEARS: i32 = 5;
/// Trusted-time monitor: wait after bootstrap before the first sample.
pub const TRUSTED_TIME_INITIAL_DELAY_MS: u64 = 5_000;
/// Trusted-clock re-check period.
pub const TRUSTED_TIME_POLL_MS: u64 = 5 * 60 * 1_000;
/// Periodic nRF retained-clock re-seed cadence while NTP remains trusted,
/// cancelling out 32.768 kHz crystal drift on long uninterrupted uptimes.
pub const TRUSTED_TIME_RESEED_MS: u64 = 60 * 60 * 1_000;
/// On-disk persistent synthetic clock stamp read at early boot (`scootie-hwclock`).
pub const DEFAULT_HWCLOCK_STAMP: &str = "/data/scootie/hwclock";

/// BLE advertising/bond commands. The
/// `scooter:bluetooth` queue drives all five; the init sequence uses the
/// restart-no-whitelist one.
pub const CMD_ADV_START_WITH_WHITELIST: u16 = 1;
pub const CMD_ADV_RESTART_NO_WHITELIST: u16 = 2;
pub const CMD_ADV_STOP: u16 = 3;
pub const CMD_DELETE_BOND: u16 = 4;
pub const CMD_DELETE_ALL_BONDS: u16 = 5;

// ------------------------------------------------------------------ battery / PM vocab

pub const BATTERY_UNKNOWN: u16 = 0;
pub const BATTERY_ASLEEP: u16 = 1;
pub const BATTERY_IDLE: u16 = 2;
pub const BATTERY_ACTIVE: u16 = 3;

/// Hibernation levels.
pub const HIBERNATION_L1: u16 = 0;
pub const HIBERNATION_L2: u16 = 1;

/// Hibernation request kinds.
pub const HIBERNATION_AUTOMATIC: u16 = 0;
pub const HIBERNATION_MANUAL: u16 = 1;

// ------------------------------------------------------------------ timing

/// The nRF52's `POWER_MANAGEMENT_IMX6_BOOT_UP_TME`
/// (`mdb-nrf52/src/power_management.c:53`): the board power-cycles the iMX if
/// it has not received a `BLE_SCOOTER_SERVICE_VERSION` request within this
/// window. This is the 2-minute check-in: without it the board power-cycles.
pub const CHECKIN_DEADLINE_MS: u64 = 120_000;
/// The nRF re-sends RESET_INFO every 10 s until the iMX ACKs it
/// (`mdb-nrf52/src/main.c:57`); resyncs are debounced across this window.
pub const RESET_RESYNC_DEBOUNCE_MS: u64 = 5_000;
/// Maximum duration `dbc:on-wait`/`dbc:off-wait` waits for the target state.
pub const DBC_WAIT_TIMEOUT_MS: u64 = 60_000;
/// Polling cadence for re-reading the dashboard state during `dbc:*-wait`.
pub const DBC_WAIT_POLL_INTERVAL_MS: u64 = 250;
/// The init sequence sleeps 50 ms between the seven init frames; the peer
/// needs the gap to service each frame.
pub const INIT_FRAME_SPACING_MS: u64 = 50;

// ------------------------------------------------------------------ link manager
//
// The link manager uses these timings.

pub const LINK_BAUD_DEFAULT: u32 = 115_200;
pub const LINK_BAUD_FAST: u32 = 1_000_000;
pub const LINK_PROBE_TIMEOUT_MS: u64 = 300;
pub const LINK_PROBE_RETRIES: u8 = 3;
pub const LINK_ACK_TIMEOUT_MS: u64 = 300;
pub const LINK_PING_TIMEOUT_MS: u64 = 200;
/// PING attempts after the upshift before giving up. The nRF switches baud only
/// once its TX ring drains, which can hold a burst of state replies right after
/// a reconnect; 20 x 200 ms = 4 s covers that while staying inside the nRF's
/// 6 s switch window.
pub const LINK_PING_RETRIES: u8 = 20;
/// The ACK must drain out of the nRF shifter before the port is reopened.
pub const LINK_REOPEN_DELAY_MS: u64 = 30;
pub const KEEPALIVE_PERIOD_MS: u64 = 5_000;
pub const KEEPALIVE_TIMEOUT_MS: u64 = 2_000;
pub const KEEPALIVE_MAX_MISSES: u8 = 2;
/// Wrong-baud peers show up as sync-hunt discards and header-CRC failures.
pub const GARBAGE_DISCARD_LIMIT: u64 = 16;
pub const GARBAGE_CRC_LIMIT: u64 = 4;

// ------------------------------------------------------------------ bus names

pub const Q_BLUETOOTH: &str = "scooter:bluetooth";
pub const Q_POWER: &str = "scooter:power";
pub const Q_STATE: &str = "scooter:state";
pub const Q_SEATBOX: &str = "scooter:seatbox";
pub const Q_BLINKER: &str = "scooter:blinker";
pub const Q_KEYCARD: &str = "scooter:keycard";
pub const Q_ALARM: &str = "scooter:alarm";

/// Wake interrupts reach the alarm FSM on this topic: accelerometer wakes are
/// published on `motion:interrupt`, which `scootie-alarm` consumes.
pub const T_MOTION_INTERRUPT: &str = "motion:interrupt";

// ------------------------------------------------------------------ firmware

/// The installed firmware directory, `/usr/share/nrf-fw`.
pub const DEFAULT_FIRMWARE_DIR: &str = "/usr/share/nrf-fw";
/// `/data/ota` (`ota.DefaultStagingDir`).
pub const DEFAULT_STAGING_DIR: &str = "/data/ota";
/// `/data/log-bundles`: the read-only log-bundle store the file-transfer
/// catalog lists.
pub const DEFAULT_LOG_BUNDLES_DIR: &str = "/data/log-bundles";
/// `/data/ble-files/inbox`: the writable upload store.
pub const DEFAULT_BLE_INBOX_DIR: &str = "/data/ble-files/inbox";
/// The DFU tool the updater execs.
pub const DEFAULT_NRFUPDATE_SCRIPT: &str = "/usr/share/nrf-fw/nrfupdate.py";
/// The USOCK serial device.
pub const DEFAULT_SERIAL_DEVICE: &str = "/dev/ttymxc1";

// ------------------------------------------------------------------ BLE tunnel
//
// The nRF relays phone ATT traffic in three USOCK frames; everything above the
// fragment header is ours.

/// nRF → iMX: one GATT write (`[path][att_payload]`).
pub const T_BLE_TUNNEL_IN: u8 = 0xB6;
/// iMX → nRF: one notification payload (`[path][att_payload]`).
pub const T_BLE_TUNNEL_OUT: u8 = 0xB7;
/// nRF → iMX: connection/session/link event.
pub const T_BLE_LINK: u8 = 0xB8;
/// iMX → nRF: arm the pairing window, payload `[ttl_s:u8]` exactly.
pub const T_BLE_PAIRING_WINDOW: u8 = 0xB9;

/// Largest `ttl_s` `access.pairing_open` accepts, and the bound the nRF
/// expects on `T_BLE_PAIRING_WINDOW`.
pub const PAIRING_WINDOW_MAX_S: u32 = 120;
/// The window a physical credential authentication arms (keycard bootstrap).
pub const PAIRING_BOOTSTRAP_TTL_S: u8 = 60;

/// The tunnel protocol version carried by `session.hello` and the `0x0705`
/// info characteristic.
pub const PROTO_VERSION: u16 = 1;
/// `LINK_CAPS` bit 0x10: this firmware speaks the tunnel. The startup gate.
pub const LINK_CAP_TUNNEL: u32 = 0x10;

/// Mux channels.
pub const CH_LINK: u8 = 0x00;
pub const CH_CTRL: u8 = 0x01;
pub const CH_TELEM: u8 = 0x02;
pub const CH_BULK: u8 = 0x03;
pub const CH_OTA: u8 = 0x04;

/// Fragment flags: bit0 FIRST, bit1 LAST.
pub const FRAG_FIRST: u8 = 0x01;
pub const FRAG_LAST: u8 = 0x02;

/// LINK payload kinds.
pub const LINK_KIND_ACK: u8 = 0x01;
pub const LINK_KIND_WINDOW: u8 = 0x02;
pub const LINK_KIND_PING: u8 = 0x03;
pub const LINK_KIND_PONG: u8 = 0x04;
pub const LINK_KIND_ERROR: u8 = 0x05;
pub const LINK_KIND_HOST_UNAVAILABLE: u8 = 0x06;
pub const LINK_KIND_DROP: u8 = 0x07;

/// `HOST_UNAVAILABLE` reasons.
pub const HOST_OFF: u8 = 1;
pub const HOST_SUSPENDED: u8 = 2;
pub const HOST_BOOTING: u8 = 3;
pub const HOST_HIBERNATING: u8 = 4;

/// `DROP` reasons (firmware relay rules and the mux reassembler).
pub const DROP_TX_FULL: u8 = 1;
pub const DROP_BAD_FRAME: u8 = 2;
pub const DROP_TOO_LARGE: u8 = 3;
pub const DROP_NO_SUBSCRIBER: u8 = 4;

/// `T_BLE_LINK` events.
pub const LINK_EV_CONNECTED: u8 = 0x01;
pub const LINK_EV_DISCONNECTED: u8 = 0x02;
pub const LINK_EV_TX_READY: u8 = 0x03;
pub const LINK_EV_TX_DISABLED: u8 = 0x04;
pub const LINK_EV_MTU_CHANGED: u8 = 0x05;
pub const LINK_EV_DROP: u8 = 0x06;
pub const LINK_EV_SEC_CHANGED: u8 = 0x07;

/// Tunnel paths (the byte the nRF stamps in front of every ATT payload).
pub const PATH_OWNER: u8 = 0;
pub const PATH_SHARE: u8 = 1;

/// Scopes. The values live once in `scootie-access`; this is a
/// re-export so the wire vocabulary and the RBAC table cannot drift.
pub use scootie_access::{
    SCOPE_ALL, SCOPE_CONTROL, SCOPE_DIAG, SCOPE_MANAGE, SCOPE_RIDE, SCOPE_VIEW,
};
/// A grant may only carry RIDE or CONTROL bits.
pub const GRANT_SCOPES: u16 = SCOPE_RIDE | SCOPE_CONTROL;

/// RPC error codes. `5` stays reserved. The three the RBAC crate owns
/// are re-exported from it — one definition, one decision.
pub use scootie_access::{E_DENIED, E_EXPIRED, E_UNKNOWN_METHOD};
pub const E_BAD_VERSION: u16 = 1;
pub const E_INVALID: u16 = 4;
pub const E_UNAVAILABLE: u16 = 6;
pub const E_NOT_FOUND: u16 = 7;
pub const E_TIMEOUT: u16 = 8;
pub const E_INTERNAL: u16 = 9;
pub const E_NO_SPACE: u16 = 10;
pub const E_INTEGRITY: u16 = 11;
pub const E_CONFLICT: u16 = 12;
pub const E_SESSION: u16 = 14;

/// Method ids.
pub const M_SESSION_HELLO: u16 = 0x0001;
pub const M_SESSION_CAPABILITIES: u16 = 0x0003;
pub const M_ACCESS_REDEEM: u16 = 0x0010;
pub const M_ACCESS_GRANT_CREATE: u16 = 0x0011;
pub const M_ACCESS_GRANT_LIST: u16 = 0x0012;
pub const M_ACCESS_GRANT_REVOKE: u16 = 0x0013;
pub const M_ACCESS_LOGOUT: u16 = 0x0014;
/// Arms the nRF pairing window (`0xB9`) for `ttl_s` seconds. MANAGE and the
/// owner path only.
pub const M_ACCESS_PAIRING_OPEN: u16 = 0x0015;
pub const M_TELEMETRY_SUBSCRIBE: u16 = 0x0100;
pub const M_TELEMETRY_UNSUBSCRIBE: u16 = 0x0101;
pub const M_TELEMETRY_SNAPSHOT: u16 = 0x0102;
pub const M_VEHICLE_LOCK: u16 = 0x0200;
pub const M_VEHICLE_UNLOCK: u16 = 0x0201;
pub const M_VEHICLE_SEATBOX_OPEN: u16 = 0x0202;
pub const M_VEHICLE_BLINKER: u16 = 0x0203;
pub const M_VEHICLE_ALARM: u16 = 0x0204;
pub const M_VEHICLE_HIBERNATE: u16 = 0x0205;
pub const M_VEHICLE_WAKE: u16 = 0x0206;
pub const M_VEHICLE_REBOOT: u16 = 0x0207;
// 0x0208 (reserved)
pub const M_VEHICLE_HIBERNATE_FOR: u16 = 0x0209;
pub const M_VEHICLE_HIBERNATE_CANCEL: u16 = 0x020A;
pub const M_SETTINGS_GET: u16 = 0x0300;
pub const M_SETTINGS_SET: u16 = 0x0301;
pub const M_SETTINGS_SCHEMA: u16 = 0x0302;
pub const M_NAV_DESTINATION_SET: u16 = 0x0400;
pub const M_NAV_DESTINATION_CLEAR: u16 = 0x0401;
pub const M_NAV_SAVED_LIST: u16 = 0x0402;
pub const M_NAV_SAVED_SAVE: u16 = 0x0403;
pub const M_NAV_SAVED_DELETE: u16 = 0x0404;
pub const M_KEYCARD_LIST: u16 = 0x0500;
pub const M_KEYCARD_ADD: u16 = 0x0501;
pub const M_KEYCARD_REMOVE: u16 = 0x0502;
// 0x0503/0x0504 were `keycard.alias_set`/`keycard.alias_clear`: the keycard
// driver has no alias support, so they are no longer advertised or sent.
pub const M_KEYCARD_PHONE_LIST: u16 = 0x0505;
pub const M_KEYCARD_PHONE_REMOVE: u16 = 0x0506;
pub const M_FILES_LIST: u16 = 0x0600;
pub const M_FILES_STAT: u16 = 0x0601;
pub const M_FILES_OPEN_READ: u16 = 0x0602;
pub const M_FILES_OPEN_WRITE: u16 = 0x0603;
pub const M_FILES_CLOSE: u16 = 0x0604;
pub const M_FILES_ABORT: u16 = 0x0605;
pub const M_OTA_START: u16 = 0x0700;
pub const M_OTA_COMPLETE: u16 = 0x0701;
pub const M_OTA_ABORT: u16 = 0x0702;
pub const M_OTA_STATUS: u16 = 0x0703;
pub const M_OTA_RANGE_OPEN: u16 = 0x0704;
pub const M_OTA_RANGE_REQ: u16 = 0x0705;
pub const M_OTA_RANGE_END: u16 = 0x0706;
pub const M_SYSTEM_VERSION: u16 = 0x0800;
pub const M_SYSTEM_RESET_INFO: u16 = 0x0801;
pub const M_SYSTEM_TIME_SET: u16 = 0x0802;
pub const M_SYSTEM_SERVICE_MODE: u16 = 0x0804;
// 0x0805 (reserved)
pub const M_SYSTEM_LTC: u16 = 0x0806;
pub const M_SYSTEM_DBC_POWER: u16 = 0x0807;
pub const M_SYSTEM_FORGET_BOND: u16 = 0x0808;
pub const M_SYSTEM_ROOT_PASSWORD_SET: u16 = 0x0809;
pub const M_HISTORY_STATUS: u16 = 0x0900;
pub const M_HISTORY_READ: u16 = 0x0901;
pub const M_HISTORY_ACK: u16 = 0x0902;
pub const M_HISTORY_FLUSH: u16 = 0x0903;

/// The method table: `(id, name, minimum scope)` — the single source of truth
/// is `scootie_access::METHOD_SCOPES`; this re-export keeps the crate's
/// historical name. Its test parses `schema/ble-mux.cddl`, so drift fails.
pub use scootie_access::METHOD_SCOPES as METHODS;

/// Paginated responses carry at most this many entries per page.
pub const PAGE_MAX: usize = 32;
/// `settings.get` accepts at most this many keys per call.
pub const SETTINGS_GET_MAX_KEYS: usize = 16;

/// `scooter_id` source: the 32-hex `/etc/machine-id`.
pub const DEFAULT_MACHINE_ID: &str = "/etc/machine-id";
/// Grant store directory and default file.
pub const DEFAULT_DATA_DIR: &str = "/data/ble";
pub const GRANTS_FILE: &str = "grants.json";
/// Live grant entries the store will hold.
pub const MAX_GRANTS: usize = 32;
/// A share redeem must arrive within this window after HELLO.
pub const REDEEM_WINDOW_MS: u64 = 30_000;
/// A serialized keycard command waits this long for the driver's result.
pub const KEYCARD_RESULT_TIMEOUT_MS: u64 = 5_000;
/// Share grant default TTL ceiling is the caller's; the proof domain tag:
pub const SHARE_DOMAIN_PREFIX: &[u8] = b"scootie-share-v1\0";

#[cfg(test)]
mod tests {
    //! The CDDL schema and this crate's vocabulary are kept in lockstep.
    //! The CDDL is parsed here, never copied, so drift in an id, name,
    //! scope, shape or the `0xB9` frame layout fails `cargo test`.

    use super::*;

    const CDDL: &str = include_str!("../../../schema/ble-mux.cddl");

    /// `(id, method, minimum scope, request shape, response shape)` parsed from
    /// the CDDL method table; reserved rows are skipped.
    fn cddl_rows() -> Vec<(u16, String, String, String, String)> {
        CDDL.lines()
            .filter_map(|line| {
                let line = line.trim_start_matches(';').trim();
                let fields: Vec<&str> = line.split('|').map(str::trim).collect();
                let [id, name, scope, request, response] = fields.as_slice() else {
                    return None;
                };
                if name.is_empty() || name.contains("reserved") {
                    return None;
                }
                let id = u16::from_str_radix(id.trim_start_matches("0x"), 16).ok()?;
                Some((
                    id,
                    name.to_string(),
                    scope.to_string(),
                    request.to_string(),
                    response.to_string(),
                ))
            })
            .collect()
    }

    fn scope_bit(name: &str) -> u16 {
        match name {
            "VIEW" => SCOPE_VIEW,
            "RIDE" => SCOPE_RIDE,
            "CONTROL" => SCOPE_CONTROL,
            "MANAGE" => SCOPE_MANAGE,
            "DIAG" => SCOPE_DIAG,
            "-" => 0,
            other => panic!("unknown scope {other:?} in the CDDL method table"),
        }
    }

    #[test]
    fn every_cddl_row_name_and_scope_matches_methods() {
        let rows = cddl_rows();
        assert!(rows.len() > 50, "parsed {} CDDL rows", rows.len());
        for (id, name, scope, ..) in &rows {
            let entry = METHODS.iter().find(|(m, ..)| m == id);
            assert_eq!(
                entry.map(|(_, n, _)| *n),
                Some(name.as_str()),
                "id {id:#06x}"
            );
            assert_eq!(
                entry.map(|(_, _, s)| *s),
                Some(scope_bit(scope)),
                "scope of {name}"
            );
        }
        assert_eq!(METHODS.len(), rows.len(), "one METHODS entry per CDDL row");
        assert!(
            rows.windows(2).all(|w| w[0].0 < w[1].0),
            "CDDL table is in id order"
        );
        assert!(
            METHODS.windows(2).all(|w| w[0].0 < w[1].0),
            "METHODS is in id order"
        );
    }

    #[test]
    fn pairing_open_row_matches_cddl() {
        let rows = cddl_rows();
        let row = rows
            .iter()
            .find(|(id, ..)| *id == M_ACCESS_PAIRING_OPEN)
            .expect("0x0015 must have a CDDL method-table row");
        assert_eq!(row.1, "access.pairing_open");
        assert_eq!(row.2, "MANAGE");
        assert_eq!(row.3, "access-pairing-open-request");
        assert_eq!(row.4, "empty");

        let entry = METHODS
            .iter()
            .find(|(id, ..)| *id == M_ACCESS_PAIRING_OPEN)
            .expect("M_ACCESS_PAIRING_OPEN must be in METHODS");
        assert_eq!((entry.1, entry.2), ("access.pairing_open", SCOPE_MANAGE));
        assert_eq!(M_ACCESS_PAIRING_OPEN, 0x0015);
        assert_eq!(
            METHODS
                .iter()
                .filter(|(id, ..)| *id == M_ACCESS_PAIRING_OPEN)
                .count(),
            1,
            "the id must appear exactly once"
        );
    }

    #[test]
    fn pairing_open_shape_and_window_frame_match_cddl() {
        // The request shape, verbatim: one u32 field, nothing optional.
        assert!(
            CDDL.lines()
                .any(|l| l.trim() == r#"access-pairing-open-request = { "ttl_s": u32 }"#),
            "the access-pairing-open-request shape changed"
        );
        // Owner-path-only, the 1..=120 bound, and the fixed error order.
        assert!(CDDL.contains("owner path only"), "owner-path rule is gone");
        assert!(CDDL.contains("ttl_s absent, 0, or greater than 120 is e=4"));
        assert!(CDDL.contains("access.pairing_open is additionally refused with e=3"));

        // The frame: iMX -> nRF, exactly one payload byte, same id and cap.
        assert!(CDDL.contains("0xB9 iMX -> nRF"));
        assert!(CDDL.contains("[ttl_s:u8]"));
        assert_eq!(T_BLE_PAIRING_WINDOW, 0xB9);
        assert_eq!(PAIRING_WINDOW_MAX_S, 120);
        assert_eq!(PAIRING_BOOTSTRAP_TTL_S, 60);
        // 120 fits the single-byte payload; the bootstrap TTL is inside it.
        assert_eq!(u8::try_from(PAIRING_WINDOW_MAX_S), Ok(120));
        const { assert!(PAIRING_BOOTSTRAP_TTL_S >= 1) };
        assert!(u32::from(PAIRING_BOOTSTRAP_TTL_S) <= PAIRING_WINDOW_MAX_S);
        // No link event may be promised for the window.
        assert!(
            !CDDL.contains("event 0x08"),
            "a new 0xB8 event was invented"
        );
    }
}
