//! Hardware register, command, fault, and timing constants for `scootie-battery`.

/// Battery BMS state words (STATUS1 bytes 0..4, little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BmsState {
    #[default]
    Unknown,
    Asleep,
    Idle,
    Active,
}

impl BmsState {
    pub fn from_word(w: u32) -> BmsState {
        match w {
            0xA498_3474 => BmsState::Asleep,
            0xB916_4828 => BmsState::Idle,
            0xC658_3518 => BmsState::Active,
            _ => BmsState::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BmsState::Unknown => "unknown",
            BmsState::Asleep => "asleep",
            BmsState::Idle => "idle",
            BmsState::Active => "active",
        }
    }
}

/// Battery NFC COMMAND words (0x0330).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum BmsCommand {
    On = 0x5050_5050,
    Off = 0xCAFE_F00D,
    InsertedInScooter = 0x4441_4E41,
    SeatboxOpened = 0x4852_5259,
    SeatboxClosed = 0x4D4B_4D4B,
}

impl BmsCommand {
    pub fn word(self) -> u32 {
        self as u32
    }
}

/// Battery fault codes.
pub type Fault = u8;
pub const FAULT_BMS_NOT_FOLLOWING_CMD: Fault = 32;
pub const FAULT_BMS_ZERO_DATA: Fault = 33;
pub const FAULT_BMS_COMMS_ERROR: Fault = 34;
pub const FAULT_NFC_READER_ERROR: Fault = 35;
/// Hardware faults occupy 1..=16.
pub const FAULT_HW_COUNT: u8 = 16;

/// Whether `fault` (1-based) is set in the pack's STATUS0 `fault_code` mask.
pub fn fault_bit(code: u16, fault: u8) -> bool {
    (code & (1 << (fault - 1))) != 0
}

/// Critical faults: 6 (critical temperature), 33 (zero data), 34 (BMS comms
/// error), and 35 (NFC reader error). Activating any of these marks the pack
/// as not present on the bus.
pub const CRITICAL_FAULTS: [Fault; 4] = [
    6, // fault_is_critical is a table lookup, not a range: 6 is below 32.
    FAULT_BMS_ZERO_DATA,
    FAULT_BMS_COMMS_ERROR,
    FAULT_NFC_READER_ERROR,
];

pub fn fault_is_critical(f: Fault) -> bool {
    CRITICAL_FAULTS.contains(&f)
}

/// Description used for the `events:faults` topic payload.
pub fn fault_description(f: Fault) -> &'static str {
    match f {
        1 => "High temperature during charging",
        2 => "Low temperature during charging",
        3 => "High temperature during discharge",
        4 => "Low temperature during discharge",
        5 => "Signal wire disconnected",
        6 => "Critical temperature level",
        7 => "Battery pack overvoltage",
        8 => "Power transistor overheating",
        9 => "Cell overvoltage",
        10 => "Battery pack undervoltage",
        11 => "Cell undervoltage",
        12 => "Charging overcurrent",
        13 => "Discharge overcurrent",
        14 => "Short circuit detected",
        15 => "Reserved fault 1",
        16 => "Reserved fault 2",
        FAULT_BMS_NOT_FOLLOWING_CMD => "Battery not responding to commands",
        FAULT_BMS_ZERO_DATA => "Battery data unavailable",
        FAULT_BMS_COMMS_ERROR => "Battery communication failed",
        FAULT_NFC_READER_ERROR => "NFC reader malfunction",
        _ => "Unknown fault",
    }
}

/// Debounce `(set, reset)` durations in milliseconds for a fault.
pub fn fault_debounce(f: Fault) -> (u64, u64) {
    match f {
        FAULT_BMS_NOT_FOLLOWING_CMD => (5_000, 10_000),
        FAULT_BMS_COMMS_ERROR => (5_000, 10_000),
        FAULT_NFC_READER_ERROR => (30_000, 0),
        // hardware faults and BMSZeroData: immediate
        _ => (0, 0),
    }
}

// ---------------------------------------------------------------- timings (ms)

pub const T_CMD: u64 = 400;
pub const T_CMD_SLOW: u64 = 1_000;
pub const T_CMD_FIRST_OPENED_AWAKE: u64 = 2_000;
pub const T_CMD_FIRST_OPENED_ASLEEP: u64 = 3_000;
pub const T_REINIT: u64 = 2_000;
pub const T_DEPARTURE: u64 = 500;
pub const T_CHECK_PRESENCE: u64 = 5_000;
/// Presence-retry backoff: the first retry stays fast for a pack that is only
/// slow to answer, then backs off to one read per second instead of hammering
/// the tag.
pub const T_CHECK_PRESENCE_POLL_MIN: u64 = 100;
pub const T_CHECK_PRESENCE_POLL_MAX: u64 = 1_000;
pub const T_OFF_CONFIRM: u64 = 3_000;
pub const T_CONFIRM_RETRY: u64 = 3_000;
pub const T_CONFIRM_DEADLINE: u64 = 9_000;
pub const T_DEFAULT_HEARTBEAT: u64 = 40_000;
/// Keep-alive interval for an enabled pack outside stand-by. Stand-by uses
/// [`T_DEFAULT_HEARTBEAT`] instead.
pub const T_UPDATE_ON: u64 = 10_000;
pub const T_DEFAULT_OFF_UPDATE: u64 = 30 * 60 * 1_000;
/// One-shot follow-up heartbeat delay after waking an asleep or unknown pack
/// with the seatbox closed, giving the pack's LED ring MCU time to finish its
/// boot sequence before receiving `SeatboxClosed`.
pub const T_CLOSED_WAKE_FOLLOWUP: u64 = 3_000;
/// Maximum consecutive `SendClosed` write retries within one heartbeat cycle
/// before falling through to `WaitUpdate` so a broken write path cannot wedge
/// the suspend inhibitor.
pub const MAX_CLOSED_CMD_RETRIES: u32 = 3;
/// How long an empty slot waits on the reader descriptor before re-checking
/// the reader itself. A tag arrival wakes the wait immediately.
pub const ABSENT_WAIT_MS: u64 = 2_500;
pub const DISCOVERY_POLL_FAST: u32 = 100;
pub const DISCOVERY_POLL_SLOW: u32 = 2_500;
pub const MAX_CONSECUTIVE_READ_FAILURES: u32 = 3;
pub const MAX_COMMS_FAILURE_BEFORE_FAULT: u32 = 3;
pub const MAX_READ_RETRIES: u32 = 5;

/// Status block addresses on the battery NFC tag (NFC Type 2 (NTAG)).
pub const ADDR_STATUS0: u16 = 0x0300;
pub const ADDR_STATUS1: u16 = 0x0310;
pub const ADDR_STATUS2: u16 = 0x0320;
pub const ADDR_COMMAND: u16 = 0x0330;
