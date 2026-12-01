//! Fixed timings and bus wire strings for the dashboard UI.

/// `HopOnStore::kIdleTimeoutMs` — 5 s of input idle commits a learned combo
/// (≥ 2 tokens) or clears a locked buffer.
pub const HOP_ON_IDLE_MS: u64 = 5_000;

/// `HopOnStore::kMinComboLength` — a learned combo shorter than this aborts.
pub const HOP_ON_MIN_TOKENS: usize = 2;

/// `HopOnStore::kBacklightDelayMs` — the lock screen stays lit this long after
/// hop-on engages, then the backlight goes off.
pub const HOP_ON_BACKLIGHT_DELAY_MS: u64 = 30_000;

/// The pipe is the combo field's delimiter (`HopOnStore::pushToken`).
pub const COMBO_SEPARATOR: char = '|';

/// The topic the vehicle port publishes a momentary-button **edge** on
/// (`scootie-vehicle::consts::TOPIC_BUTTONS`, `redis.go` `PublishButtonEvent`):
/// `"<input>:on"` / `"<input>:off"`. The UI consumes it event-driven so a
/// sub-second tap is never lost to the ~600 ms hash pump; the `vehicle` hash
/// stays the *state* source (`brake:left` level, for the 3 s both-brakes hold).
pub const TOPIC_BUTTONS: &str = "buttons";

/// The momentary inputs whose `buttons` edges drive the gesture detector — the
/// four the vehicle port's `publish_input_level` emits events for (the seatbox
/// lock sensor and the blinker switch carry events the UI does not gesture on).
pub const MOMENTARY_INPUTS: &[&str] = &["brake:left", "brake:right", "seatbox", "horn"];

/// The vehicle-state wire strings the UI keys off (`scootie-vehicle` consts).
pub const STATE_SHUTTING_DOWN: &str = "shutting-down";
pub const STATE_HOP_ON: &str = "hop-on";
pub const STATE_HOP_ON_LEARNING: &str = "hop-on-learning";
pub const STATE_PARKED: &str = "parked";
pub const STATE_READY_TO_DRIVE: &str = "ready-to-drive";
pub const STATE_WAITING_HIBERNATION: &str = "waiting-hibernation";
pub const STATE_WAITING_HIBERNATION_SEATBOX: &str = "waiting-hibernation-seatbox";
pub const STATE_WAITING_HIBERNATION_CONFIRM: &str = "waiting-hibernation-confirm";
pub const STATE_UPDATING: &str = "updating";

/// Command queues consumed by peer services.
pub const Q_KEYCARD: &str = "scooter:keycard";
pub const Q_UPDATE_MDB: &str = "scooter:update:mdb";
pub const Q_UPDATE_DBC: &str = "scooter:update:dbc";

/// GPS fixes older than this are considered stale (`gps_recent_fix`).
pub const GPS_FIX_STALE_MS: u64 = 15_000;

/// Auto-lock countdown overlay appears during the final 60 s before standby.
pub const AUTO_LOCK_OVERLAY_WINDOW_SECS: i64 = 60;

/// `ShortcutMenuStore::ITEM_CYCLE_MS` — the shortcut menu advances its selection
/// every 750 ms while visible (`seatbox` long-tap → release to confirm).
pub const SHORTCUT_CYCLE_MS: u64 = 750;

/// Fallback shortcut items when `dashboard.shortcut-menu.items` is absent or
/// invalid JSON.
pub const DEFAULT_SHORTCUT_ITEMS: &[&str] = &["view", "theme"];

/// `VersionOverlay.qml` — both brakes held this long while parked raises the
/// build-versions overlay.
pub const VERSION_HOLD_MS: u64 = 3_000;

/// The active-fault set names the services publish (`scootie-ecu::fault_raise`,
/// `scootie-battery`). Redis sets, read with `set_all`, not hash fields.
pub const FAULT_ENGINE_ECU: &str = "engine-ecu:fault";
pub const FAULT_BATTERY0: &str = "battery:0:fault";
pub const FAULT_BATTERY1: &str = "battery:1:fault";
