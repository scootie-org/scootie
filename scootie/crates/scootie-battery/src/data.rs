//! Battery data model and decoding, ported one-to-one from
//! `battery-service/battery/{types,battery_status}.go`. Pure: no bus, no
//! device, no time except what the caller passes in.

use crate::consts::BmsState;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TempState {
    #[default]
    Unknown,
    Cold,
    Hot,
    Ideal,
}

impl TempState {
    pub fn as_str(self) -> &'static str {
        match self {
            TempState::Cold => "cold",
            TempState::Hot => "hot",
            TempState::Ideal => "ideal",
            TempState::Unknown => "unknown",
        }
    }
}

pub const TEMP_COLD_LIMIT: i32 = 2;
pub const TEMP_HOT_LIMIT: i32 = 43;

/// Sensors 0/1 pegged at exactly these values mean "no measurement".
pub const SENSORS01_EXTREME_HOT: i32 = 105;
pub const SENSORS01_EXTREME_COLD: i32 = -40;
/// An extreme is believed only when the previous sample was already near it.
pub const SENSORS01_HOT_CREDIBLE_FROM: i32 = 80;
pub const SENSORS01_COLD_CREDIBLE_TO: i32 = -20;
/// A previous sample older than this counts as absent.
pub const SENSORS01_PREVIOUS_MAX_AGE_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BmsData {
    pub present: bool,
    pub voltage: u64,
    pub current: i64,
    pub fw_version: String,
    pub charge: u64,
    pub fault_code: u16,
    pub temperature: [i32; 4],
    pub temperature_state: TempState,
    pub state_of_health: u8,
    pub low_soc: bool,
    pub state: BmsState,
    pub serial_number: String,
    pub manufacturing_date: String,
    pub cycle_count: u64,
    pub remaining_capacity: u64,
    pub full_capacity: u64,
    pub empty_or_0_data: i32,
}

impl Default for BmsState {
    fn default() -> Self {
        BmsState::Unknown
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sensors01Sample {
    pub valid: bool,
    pub temperature: [i32; 2],
    pub voltage: u64,
    pub current: i64,
}

/// The pack is drained: the BMS itself flags low SoC and charge is 0.
pub fn is_battery_empty(d: &BmsData) -> bool {
    d.low_soc && d.charge == 0
}

/// Decide the pack temperature state; `use_sensors01` is false when sensors 0/1
/// are on an unbelievable extreme and there is nothing to substitute.
pub fn update_temperature_state(d: &mut BmsData, use_sensors01: bool) {
    let chans: &[i32] = if use_sensors01 {
        &d.temperature
    } else {
        &d.temperature[2..]
    };
    for &t in chans {
        if t <= TEMP_COLD_LIMIT {
            d.temperature_state = TempState::Cold;
            return;
        }
        if t >= TEMP_HOT_LIMIT {
            d.temperature_state = TempState::Hot;
            return;
        }
    }
    d.temperature_state = TempState::Ideal;
}

/// `sensors01Suspect` — both channels on the same extreme with nothing to make
/// it credible.
pub fn sensors01_suspect(t0: i32, t1: i32, prev: Sensors01Sample, prev_age_ms: u64) -> bool {
    let at_hot = t0 == SENSORS01_EXTREME_HOT && t1 == SENSORS01_EXTREME_HOT;
    let at_cold = t0 == SENSORS01_EXTREME_COLD && t1 == SENSORS01_EXTREME_COLD;
    if !at_hot && !at_cold {
        return false;
    }
    if !prev.valid || prev_age_ms > SENSORS01_PREVIOUS_MAX_AGE_MS {
        return true;
    }
    if at_hot {
        prev.temperature[0] < SENSORS01_HOT_CREDIBLE_FROM
            && prev.temperature[1] < SENSORS01_HOT_CREDIBLE_FROM
    } else {
        prev.temperature[0] > SENSORS01_COLD_CREDIBLE_TO
            && prev.temperature[1] > SENSORS01_COLD_CREDIBLE_TO
    }
}

/// `applySensors01Guard`: stand in the last believed values for the fields that
/// go wrong together with sensors 0/1. Returns whether sensors 0/1 may be used.
pub fn apply_sensors01_guard(
    d: &mut BmsData,
    last_good: &mut Sensors01Sample,
    last_good_time_ms: u64,
    now_ms: u64,
    artifacts: &mut u64,
) -> bool {
    let age = now_ms.saturating_sub(last_good_time_ms);
    if !sensors01_suspect(d.temperature[0], d.temperature[1], *last_good, age) {
        *last_good = Sensors01Sample {
            valid: true,
            temperature: [d.temperature[0], d.temperature[1]],
            voltage: d.voltage,
            current: d.current,
        };
        return true;
    }
    *artifacts += 1;
    if !last_good.valid {
        return false;
    }
    d.temperature[0] = last_good.temperature[0];
    d.temperature[1] = last_good.temperature[1];
    d.voltage = last_good.voltage;
    d.current = last_good.current;
    true
}

/// `statusFrameChanged` — anything the pack measures or counts moved.
pub fn status_frame_changed(a: &BmsData, b: &BmsData) -> bool {
    a.voltage != b.voltage
        || a.current != b.current
        || a.charge != b.charge
        || a.state != b.state
        || a.temperature != b.temperature
        || a.cycle_count != b.cycle_count
}

#[derive(Clone, Debug, Default)]
pub struct TagFreshness {
    pub unconfirmed: bool,
    pub have_frame: bool,
    pub since_ms: u64,
    pub frame: BmsData,
}

impl TagFreshness {
    pub fn mark(&mut self, now_ms: u64) {
        *self = TagFreshness {
            unconfirmed: true,
            since_ms: now_ms,
            ..Default::default()
        };
    }
    pub fn expired(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.since_ms) >= crate::consts::T_CONFIRM_DEADLINE
    }
}

/// `parseStatusData` — decode STATUS0/1/2. Returns `false` on empty/zero data
/// (the caller reports not-present), `true` when a frame was decoded.
/// Fault/sensors handling stays with the reader.
pub fn decode_status_blocks(
    d: &mut BmsData,
    status0: &[u8],
    status1: &[u8],
    status2: &[u8],
) -> bool {
    if status0.is_empty() || status1.is_empty() || status2.is_empty() {
        d.empty_or_0_data += 1;
        return false;
    }
    // Any all-zero 16-byte block is invalid zero data, not a frame: fail the
    // whole status read so a partially-zero tag never decodes as a pack with
    // unreadable fields (this is how the SRAM-mirror fault appears on the wire).
    let any_zero = [status0, status1, status2]
        .iter()
        .any(|b| b.iter().all(|&x| x == 0));
    if any_zero {
        d.empty_or_0_data += 1;
        return false;
    }

    d.present = true;
    d.empty_or_0_data = 0;

    if status0.len() >= 16 {
        d.voltage = u16::from_le_bytes([status0[0], status0[1]]) as u64;
        d.current = i16::from_le_bytes([status0[2], status0[3]]) as i64;
        d.fw_version = format!("{}.{}", status0[4], status0[5]);
        d.remaining_capacity = u16::from_le_bytes([status0[6], status0[7]]) as u64;
        d.full_capacity = u16::from_le_bytes([status0[8], status0[9]]) as u64;
        d.charge = if d.full_capacity == 0 {
            0
        } else {
            (d.remaining_capacity * 100 + d.full_capacity / 2) / d.full_capacity
        };
        d.fault_code = u16::from_le_bytes([status0[10], status0[11]]);
        d.temperature[0] = status0[12] as i8 as i32;
        d.temperature[1] = status0[13] as i8 as i32;
        d.state_of_health = status0[14];
        d.low_soc = status0[15] != 0;
    }

    if status1.len() >= 16 {
        let word = u32::from_le_bytes([status1[0], status1[1], status1[2], status1[3]]);
        d.state = BmsState::from_word(word);
        d.serial_number = String::from_utf8_lossy(&status1[4..16]).into_owned();
    }

    if status2.len() >= 16 {
        if d.serial_number.len() >= 12 {
            d.serial_number
                .push_str(&String::from_utf8_lossy(&status2[0..4]));
        }
        if status2.len() >= 12 {
            d.manufacturing_date = format!(
                "{}{}{}{}-{}{}-{}{}",
                status2[4] as char,
                status2[5] as char,
                status2[6] as char,
                status2[7] as char,
                status2[8] as char,
                status2[9] as char,
                status2[10] as char,
                status2[11] as char
            );
        }
        if status2.len() >= 14 {
            d.cycle_count = u16::from_le_bytes([status2[12], status2[13]]) as u64;
        }
        if status2.len() >= 16 {
            d.temperature[2] = status2[14] as i8 as i32;
            d.temperature[3] = status2[15] as i8 as i32;
        }
    }

    true
}
