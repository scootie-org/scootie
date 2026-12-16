//! Durable offline telemetry history ring.
//!
//! The ring is a fixed 512 KiB preallocated file (`history.ring`) holding
//! 55-byte little-endian [`HistorySample`] records in slot order `seq % 9532`.
//! `history.meta` is a small JSON object (`head`, `next_seq`, `cloud_ack`,
//! `phone_ack`, `boot_id`, `boot_seq`) written atomically. Samples are buffered
//! in RAM and written with `pwrite`, `fdatasync` and a metadata persist at most
//! every 5 minutes while ready-to-drive / 15 minutes otherwise, and on shutdown
//! or any read/flush/ack.
//!
//! Cursor semantics follow the shared contract: `head` is the exclusive next
//! sequence, `oldest = max(head - slots, min(head, max(cloud_ack, phone_ack)))`,
//! and a read below `oldest` returns `gap=true` and starts at `oldest`.
//!
//! Bus RPC binary payloads (little-endian, compact):
//! * `history.status` request: empty; response: `oldest u64, head u64,
//!   cloud_ack u64, phone_ack u64` (32 bytes).
//! * `history.read` request: `cursor u64, limit u16` (10 bytes); response:
//!   `gap u8, cursor u64, next u64, head u64, oldest u64, records [...*55]`
//!   (33-byte header then `count * 55` bytes).
//! * `history.ack` request: `cursor u64` (8 bytes); response empty.
//! * `history.flush` request and response empty.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::json::Json;

pub const RECORD_LEN: usize = 55;
pub const RING_BYTES: u64 = 512 * 1024;
pub const SLOT_COUNT: u64 = RING_BYTES / RECORD_LEN as u64;
pub const DEFAULT_DATA_DIR: &str = "/data/telemetry-service";
pub const RING_FILE: &str = "history.ring";
pub const META_FILE: &str = "history.meta";

pub const SAMPLE_RIDING_MS: u64 = 30_000;
pub const SAMPLE_PARKED_MS: u64 = 300_000;
pub const FLUSH_RIDING_MS: u64 = 5 * 60_000;
pub const FLUSH_PARKED_MS: u64 = 15 * 60_000;

pub const STATE_UNKNOWN: u8 = 0;
pub const STATE_READY_TO_DRIVE: u8 = 1;
pub const STATE_PARKED: u8 = 2;
pub const STATE_STAND_BY: u8 = 3;
pub const STATE_HOP_ON: u8 = 4;
pub const STATE_HOP_ON_LEARNING: u8 = 5;
pub const STATE_HIBERNATING: u8 = 6;
pub const STATE_OTHER: u8 = 7;

pub const FLAG_CLOCK_TRUSTED: u8 = 0x01;
pub const UNKNOWN_PCT: u8 = 255;
pub const UNKNOWN_LAT_E7: i32 = i32::MIN;
pub const UNKNOWN_TEMP_DECI_C: i16 = i16::MIN;

pub const RPC_STATUS: &str = "history.status";
pub const RPC_READ: &str = "history.read";
pub const RPC_ACK: &str = "history.ack";
pub const RPC_FLUSH: &str = "history.flush";
pub const RPC_METHODS: [&str; 4] = [RPC_STATUS, RPC_READ, RPC_ACK, RPC_FLUSH];
pub const BLE_READ_LIMIT_MAX: u16 = 28;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Map a collected `vehicle.state` wire string to the shared enum.
pub fn state_from_wire(raw: &str) -> u8 {
    match raw.trim() {
        "ready-to-drive" => STATE_READY_TO_DRIVE,
        "parked" => STATE_PARKED,
        "stand-by" => STATE_STAND_BY,
        "hop-on" => STATE_HOP_ON,
        "hop-on-learning" => STATE_HOP_ON_LEARNING,
        "hibernating" => STATE_HIBERNATING,
        "" => STATE_UNKNOWN,
        _ => STATE_OTHER,
    }
}

/// One 55-byte history record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HistorySample {
    pub boot_id: u32,
    pub boot_seq: u32,
    pub boottime_s: u32,
    pub wall_ms: i64,
    pub odometer_m: u32,
    pub speed_kmh: f32,
    pub max_speed_kmh: f32,
    pub power_w: f32,
    pub battery_pct: u8,
    pub pack0_pct: u8,
    pub pack1_pct: u8,
    pub aux_pct: u8,
    pub cb_pct: u8,
    pub lat_e7: i32,
    pub lng_e7: i32,
    pub motor_temp_deci_c: i16,
    pub ambient_temp_deci_c: i16,
    pub state: u8,
    pub flags: u8,
}

impl Default for HistorySample {
    fn default() -> Self {
        Self {
            boot_id: 0,
            boot_seq: 0,
            boottime_s: 0,
            wall_ms: 0,
            odometer_m: 0,
            speed_kmh: f32::NAN,
            max_speed_kmh: f32::NAN,
            power_w: f32::NAN,
            battery_pct: UNKNOWN_PCT,
            pack0_pct: UNKNOWN_PCT,
            pack1_pct: UNKNOWN_PCT,
            aux_pct: UNKNOWN_PCT,
            cb_pct: UNKNOWN_PCT,
            lat_e7: UNKNOWN_LAT_E7,
            lng_e7: UNKNOWN_LAT_E7,
            motor_temp_deci_c: UNKNOWN_TEMP_DECI_C,
            ambient_temp_deci_c: UNKNOWN_TEMP_DECI_C,
            state: STATE_UNKNOWN,
            flags: 0,
        }
    }
}

impl HistorySample {
    pub fn sample_id(&self) -> String {
        format!("{:08x}-{}", self.boot_id, self.boot_seq)
    }

    pub fn encode(&self) -> [u8; RECORD_LEN] {
        let mut out = [0u8; RECORD_LEN];
        out[0..4].copy_from_slice(&self.boot_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.boot_seq.to_le_bytes());
        out[8..12].copy_from_slice(&self.boottime_s.to_le_bytes());
        out[12..20].copy_from_slice(&self.wall_ms.to_le_bytes());
        out[20..24].copy_from_slice(&self.odometer_m.to_le_bytes());
        out[24..28].copy_from_slice(&self.speed_kmh.to_le_bytes());
        out[28..32].copy_from_slice(&self.max_speed_kmh.to_le_bytes());
        out[32..36].copy_from_slice(&self.power_w.to_le_bytes());
        out[36] = self.battery_pct;
        out[37] = self.pack0_pct;
        out[38] = self.pack1_pct;
        out[39] = self.aux_pct;
        out[40] = self.cb_pct;
        out[41..45].copy_from_slice(&self.lat_e7.to_le_bytes());
        out[45..49].copy_from_slice(&self.lng_e7.to_le_bytes());
        out[49..51].copy_from_slice(&self.motor_temp_deci_c.to_le_bytes());
        out[51..53].copy_from_slice(&self.ambient_temp_deci_c.to_le_bytes());
        out[53] = self.state;
        out[54] = self.flags;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < RECORD_LEN {
            return Err(format!(
                "history record needs {RECORD_LEN} bytes, got {}",
                bytes.len()
            ));
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let i32_at = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let i64_at = |at: usize| i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let f32_at = |at: usize| f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let i16_at = |at: usize| i16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
        Ok(Self {
            boot_id: u32_at(0),
            boot_seq: u32_at(4),
            boottime_s: u32_at(8),
            wall_ms: i64_at(12),
            odometer_m: u32_at(20),
            speed_kmh: f32_at(24),
            max_speed_kmh: f32_at(28),
            power_w: f32_at(32),
            battery_pct: bytes[36],
            pack0_pct: bytes[37],
            pack1_pct: bytes[38],
            aux_pct: bytes[39],
            cb_pct: bytes[40],
            lat_e7: i32_at(41),
            lng_e7: i32_at(45),
            motor_temp_deci_c: i16_at(49),
            ambient_temp_deci_c: i16_at(51),
            state: bytes[53],
            flags: bytes[54],
        })
    }

    /// Build a record payload from the same collected state snapshot the cloud
    /// bridge publishes. `wall_ms` and `boottime_ms` come from the caller's
    /// clock; `boot_id`/`boot_seq` are assigned by [`History`].
    pub fn from_collected(
        collected: &Json,
        clock_trusted: bool,
        wall_ms: i64,
        boottime_ms: u64,
    ) -> Self {
        let raw_state = text_field(collected, "vehicle", "state").unwrap_or_default();
        let state = state_from_wire(&raw_state);
        let odometer = number_field(collected, "engine-ecu", "odometer")
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round().min(u32::MAX as f64) as u32)
            .unwrap_or(0);
        let speed = number_field(collected, "engine-ecu", "corrected-speed")
            .or_else(|| number_field(collected, "engine-ecu", "speed"))
            .map(|v| v as f32);
        let max_speed = number_field(collected, "engine-ecu", "max-speed-kmh")
            .or_else(|| number_field(collected, "engine-ecu", "max-speed"))
            .map(|v| v as f32);
        let power_w = number_field(collected, "engine-ecu", "power").map(|mw| (mw / 1000.0) as f32);

        let pack0 = pack_pct(collected, "battery:0");
        let pack1 = pack_pct(collected, "battery:1");
        let aux = pack_pct(collected, "aux-battery");
        let cb = pack_pct(collected, "cb-battery");
        let battery = average_pct(pack0, pack1);

        let (lat_e7, lng_e7) = gps_e7(collected);
        let motor_temp_deci_c = temperature_deci(collected, "engine-ecu", "temperature");
        let ambient_temp_deci_c = temperature_deci(collected, "scooter", "temperature");

        Self {
            boot_id: 0,
            boot_seq: 0,
            boottime_s: (boottime_ms / 1000).min(u32::MAX as u64) as u32,
            wall_ms,
            odometer_m: odometer,
            speed_kmh: speed.unwrap_or(f32::NAN),
            max_speed_kmh: max_speed.unwrap_or(f32::NAN),
            power_w: power_w.unwrap_or(f32::NAN),
            battery_pct: battery,
            pack0_pct: pack0,
            pack1_pct: pack1,
            aux_pct: aux,
            cb_pct: cb,
            lat_e7,
            lng_e7,
            motor_temp_deci_c,
            ambient_temp_deci_c,
            state,
            flags: if clock_trusted { FLAG_CLOCK_TRUSTED } else { 0 },
        }
    }
}

/// True when the `clock` state hash names a trusted source with a sync stamp.
pub fn clock_trusted(source: Option<&str>, synced_at: Option<&str>) -> bool {
    let trusted_source = matches!(
        source.map(str::trim),
        Some("gps" | "ble" | "nrf-rtc" | "ntp")
    );
    let stamped = synced_at.is_some_and(|s| !s.trim().is_empty());
    trusted_source && stamped
}

fn field<'a>(collected: &'a Json, wire: &str, name: &str) -> Option<&'a Json> {
    collected.get(wire)?.get(name)
}

fn text_field(collected: &Json, wire: &str, name: &str) -> Option<String> {
    match field(collected, wire, name)? {
        Json::String(text) => Some(text.clone()),
        Json::Null => None,
        other => Some(other.to_string()),
    }
}

fn number_json(value: &Json) -> Option<f64> {
    let parsed = match value {
        Json::String(text) => text.trim().parse::<f64>().ok()?,
        Json::Number(number) => number.as_f64()?,
        _ => return None,
    };
    (parsed.is_finite() && !parsed.is_nan()).then_some(parsed)
}

fn number_field(collected: &Json, wire: &str, name: &str) -> Option<f64> {
    number_json(field(collected, wire, name)?)
}

fn present_false(value: Option<&Json>) -> bool {
    match value {
        Some(Json::Bool(false)) => true,
        Some(Json::String(text)) => matches!(text.trim(), "false" | "0"),
        Some(Json::Number(number)) => number.as_i64() == Some(0),
        _ => false,
    }
}

fn pack_pct(collected: &Json, wire: &str) -> u8 {
    if present_false(field(collected, wire, "present")) {
        return UNKNOWN_PCT;
    }
    let Some(value) = number_field(collected, wire, "charge") else {
        return UNKNOWN_PCT;
    };
    value.round().clamp(0.0, 100.0) as u8
}

fn average_pct(pack0: u8, pack1: u8) -> u8 {
    let mut sum = 0u32;
    let mut count = 0u32;
    for pct in [pack0, pack1] {
        if pct != UNKNOWN_PCT {
            sum += u32::from(pct);
            count += 1;
        }
    }
    if count == 0 {
        UNKNOWN_PCT
    } else {
        ((sum as f64 / count as f64).round() as u32).min(100) as u8
    }
}

fn gps_e7(collected: &Json) -> (i32, i32) {
    let Some(fix) = text_field(collected, "gps", "fix") else {
        return (UNKNOWN_LAT_E7, UNKNOWN_LAT_E7);
    };
    let fix = fix.trim().to_ascii_lowercase();
    if fix.is_empty() || fix == "none" {
        return (UNKNOWN_LAT_E7, UNKNOWN_LAT_E7);
    }
    let (Some(lat), Some(lng)) = (
        number_field(collected, "gps", "latitude"),
        number_field(collected, "gps", "longitude"),
    ) else {
        return (UNKNOWN_LAT_E7, UNKNOWN_LAT_E7);
    };
    if !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lng)
        || (lat == 0.0 && lng == 0.0)
    {
        return (UNKNOWN_LAT_E7, UNKNOWN_LAT_E7);
    }
    let lat_e7 = (lat * 1e7).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    let lng_e7 = (lng * 1e7).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    (lat_e7, lng_e7)
}

fn temperature_deci(collected: &Json, wire: &str, name: &str) -> i16 {
    match number_field(collected, wire, name) {
        Some(celsius) => (celsius * 10.0)
            .round()
            .clamp(i16::MIN as f64 + 1.0, i16::MAX as f64) as i16,
        None => UNKNOWN_TEMP_DECI_C,
    }
}

/// Configuration for opening the telemetry history store.
#[derive(Clone, Debug)]
pub struct HistoryConfig {
    pub data_dir: PathBuf,
    /// Stable per-boot id; `0` lets the store retain the metadata boot id.
    pub boot_id: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            boot_id: 0,
        }
    }
}

impl HistoryConfig {
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: dir.into(),
            boot_id: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleDue {
    Initial,
    Transition,
    Cadence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryStatus {
    pub oldest: u64,
    pub head: u64,
    pub cloud_ack: u64,
    pub phone_ack: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    pub gap: bool,
    pub cursor: u64,
    pub next: u64,
    pub head: u64,
    pub oldest: u64,
    pub records: Vec<u8>,
}

impl HistoryPage {
    pub fn count(&self) -> usize {
        self.records.len() / RECORD_LEN
    }
}

pub struct History {
    dir: PathBuf,
    ring_path: PathBuf,
    meta_path: PathBuf,
    ring: File,
    head: u64,
    cloud_ack: u64,
    phone_ack: u64,
    pending: VecDeque<(u64, [u8; RECORD_LEN])>,
    meta_dirty: bool,
    boot_id: u32,
    boot_seq: u32,
    last_vehicle_state: Option<String>,
    last_state_enum: u8,
    next_sample_at: Option<u64>,
    last_flush_at: u64,
    next_flush_at: Option<u64>,
}

impl History {
    pub fn open(cfg: HistoryConfig) -> io::Result<Self> {
        let dir = cfg.data_dir;
        fs::create_dir_all(&dir)?;
        let ring_path = dir.join(RING_FILE);
        let meta_path = dir.join(META_FILE);
        let ring = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&ring_path)?;
        if ring.metadata()?.len() != RING_BYTES {
            ring.set_len(RING_BYTES)?;
            ring.sync_data()?;
        }

        let mut head = 0u64;
        let mut cloud_ack = 0u64;
        let mut phone_ack = 0u64;
        let mut meta_boot_id = 0u32;
        let mut meta_boot_seq = 0u32;
        match fs::read(&meta_path) {
            Ok(bytes) => match serde_json::from_slice::<Json>(&bytes) {
                Ok(value) => {
                    let get_u64 = |name: &str| value.get(name).and_then(Json::as_u64);
                    head = get_u64("head").or_else(|| get_u64("next_seq")).unwrap_or(0);
                    cloud_ack = get_u64("cloud_ack").unwrap_or(0).min(head);
                    phone_ack = get_u64("phone_ack").unwrap_or(0).min(head);
                    meta_boot_id = get_u64("boot_id").unwrap_or(0) as u32;
                    meta_boot_seq = get_u64("boot_seq").unwrap_or(0) as u32;
                }
                Err(e) => {
                    log::warn!("history metadata {meta_path:?} is invalid ({e}); starting empty")
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let boot_id = if cfg.boot_id != 0 {
            cfg.boot_id
        } else if meta_boot_id != 0 {
            meta_boot_id
        } else {
            1
        };
        let boot_seq = if meta_boot_id == boot_id {
            meta_boot_seq
        } else {
            0
        };

        Ok(Self {
            dir,
            ring_path,
            meta_path,
            ring,
            head,
            cloud_ack,
            phone_ack,
            pending: VecDeque::new(),
            meta_dirty: false,
            boot_id,
            boot_seq,
            last_vehicle_state: None,
            last_state_enum: STATE_UNKNOWN,
            next_sample_at: None,
            last_flush_at: 0,
            next_flush_at: None,
        })
    }

    pub fn ring_path(&self) -> &Path {
        &self.ring_path
    }
    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }
    pub fn head(&self) -> u64 {
        self.head
    }
    pub fn cloud_ack(&self) -> u64 {
        self.cloud_ack
    }
    pub fn phone_ack(&self) -> u64 {
        self.phone_ack
    }
    pub fn boot_id(&self) -> u32 {
        self.boot_id
    }
    pub fn boot_seq(&self) -> u32 {
        self.boot_seq
    }
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn oldest(&self) -> u64 {
        let hard = self.head.saturating_sub(SLOT_COUNT);
        let acked = self.cloud_ack.max(self.phone_ack).min(self.head);
        hard.max(acked)
    }

    pub fn status(&self) -> HistoryStatus {
        HistoryStatus {
            oldest: self.oldest(),
            head: self.head,
            cloud_ack: self.cloud_ack,
            phone_ack: self.phone_ack,
        }
    }

    /// Next timer deadline (sample cadence or periodic flush), if any.
    pub fn next_deadline(&self) -> Option<u64> {
        match (self.next_sample_at, self.next_flush_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn sample_due(&self, now_ms: u64, vehicle_state_raw: &str) -> Option<SampleDue> {
        match self.last_vehicle_state.as_deref() {
            None => return Some(SampleDue::Initial),
            Some(previous) if previous != vehicle_state_raw => return Some(SampleDue::Transition),
            _ => {}
        }
        match self.next_sample_at {
            None => Some(SampleDue::Initial),
            Some(at) if now_ms >= at => Some(SampleDue::Cadence),
            _ => None,
        }
    }

    pub fn flush_due(&self, now_ms: u64) -> bool {
        self.next_flush_at.is_some_and(|at| now_ms >= at)
    }

    /// Record one sample, advancing `head` and the cadence/flush timers.
    pub fn record_sample(
        &mut self,
        now_ms: u64,
        vehicle_state_raw: &str,
        mut sample: HistorySample,
        wall_ms: i64,
        boottime_ms: u64,
    ) -> io::Result<u64> {
        sample.boot_id = self.boot_id;
        sample.boot_seq = self.boot_seq;
        sample.wall_ms = wall_ms;
        sample.boottime_s = (boottime_ms / 1000).min(u32::MAX as u64) as u32;
        sample.state = state_from_wire(vehicle_state_raw);

        let seq = self.head;
        let encoded = sample.encode();
        self.pending.push_back((seq, encoded));
        self.head = self.head.saturating_add(1);
        self.boot_seq = self.boot_seq.wrapping_add(1);
        self.meta_dirty = true;

        // Bound the in-RAM tail to the hard ring bound: slots older than the
        // newest SLOT_COUNT records are unrecoverable even before a flush.
        let keep_from = self.head.saturating_sub(SLOT_COUNT);
        while self
            .pending
            .front()
            .is_some_and(|(pending_seq, _)| *pending_seq < keep_from)
        {
            self.pending.pop_front();
        }
        let acked = self.oldest();
        while self
            .pending
            .front()
            .is_some_and(|(pending_seq, _)| *pending_seq < acked)
        {
            self.pending.pop_front();
        }

        let previous_state = self.last_vehicle_state.take();
        let previous_enum = self.last_state_enum;
        let state_enum = state_from_wire(vehicle_state_raw);
        self.last_vehicle_state = Some(vehicle_state_raw.to_string());
        self.last_state_enum = state_enum;
        self.next_sample_at = Some(now_ms.saturating_add(sample_interval_ms(state_enum)));

        let flush_interval = flush_interval_ms(state_enum);
        let candidate = now_ms.saturating_add(flush_interval);
        self.next_flush_at = Some(match self.next_flush_at {
            Some(existing) if previous_state.is_some() && previous_enum == state_enum => existing,
            Some(existing) => existing.min(candidate),
            None => candidate,
        });
        Ok(seq)
    }

    /// Persist buffered ring writes and metadata atomically. Called on timers,
    /// shutdown, and every read/flush/ack; a clean flush only advances timers.
    pub fn flush(&mut self, now_ms: u64) -> io::Result<()> {
        let dirty = !self.pending.is_empty() || self.meta_dirty;
        if dirty {
            while let Some((seq, record)) = self.pending.front().copied() {
                let offset = (seq % SLOT_COUNT) * RECORD_LEN as u64;
                write_all_at(&self.ring, &record, offset)?;
                self.pending.pop_front();
            }
            self.ring.sync_data()?;
            self.persist_meta()?;
            self.meta_dirty = false;
        }
        self.last_flush_at = now_ms;
        self.next_flush_at = Some(now_ms.saturating_add(flush_interval_ms(self.last_state_enum)));
        Ok(())
    }

    fn persist_meta(&self) -> io::Result<()> {
        let mut map = serde_json::Map::new();
        map.insert("head".into(), Json::from(self.head));
        map.insert("next_seq".into(), Json::from(self.head));
        map.insert("cloud_ack".into(), Json::from(self.cloud_ack));
        map.insert("phone_ack".into(), Json::from(self.phone_ack));
        map.insert("boot_id".into(), Json::from(self.boot_id));
        map.insert("boot_seq".into(), Json::from(self.boot_seq));
        let bytes = serde_json::to_vec(&Json::Object(map)).map_err(io::Error::other)?;
        let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!(".{META_FILE}.tmp-{}-{nonce}", std::process::id()));
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.meta_path)?;
        if let Ok(dir) = File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Read up to `limit` records starting at the effective cursor. Flushes
    /// pending writes first so the page is durable.
    pub fn read_page(&mut self, cursor: u64, limit: u16, now_ms: u64) -> io::Result<HistoryPage> {
        self.flush(now_ms)?;
        Ok(self.read_page_flushed(cursor, u64::from(limit)))
    }

    fn read_page_flushed(&self, cursor: u64, limit: u64) -> HistoryPage {
        let oldest = self.oldest();
        let head = self.head;
        let (gap, start) = if cursor > head {
            (true, head)
        } else if cursor < oldest {
            (true, oldest)
        } else {
            (false, cursor)
        };
        let count = if limit == 0 || start >= head {
            0
        } else {
            limit.min(head - start).min(SLOT_COUNT)
        };
        let mut records = Vec::with_capacity(count as usize * RECORD_LEN);
        if count > 0 {
            let start_offset = (start % SLOT_COUNT) * RECORD_LEN as u64;
            let total = count * RECORD_LEN as u64;
            let usable = SLOT_COUNT * RECORD_LEN as u64;
            let first = total.min(usable - start_offset);
            let mut chunk = vec![0u8; first as usize];
            if let Err(e) = read_exact_at(&self.ring, &mut chunk, start_offset) {
                log::warn!("history ring read failed: {e}");
                chunk.clear();
            }
            records.extend_from_slice(&chunk);
            if chunk.len() as u64 == first && total > first {
                let rest = total - first;
                let mut tail = vec![0u8; rest as usize];
                if let Err(e) = read_exact_at(&self.ring, &mut tail, 0) {
                    log::warn!("history ring wrap read failed: {e}");
                    tail.clear();
                }
                records.extend_from_slice(&tail);
            }
        }
        let returned = records.len() as u64 / RECORD_LEN as u64;
        HistoryPage {
            gap,
            cursor: start,
            next: start.saturating_add(returned),
            head,
            oldest,
            records,
        }
    }

    pub fn ack_phone(&mut self, cursor: u64, now_ms: u64) -> io::Result<()> {
        let clamped = cursor.min(self.head);
        if clamped > self.phone_ack {
            self.phone_ack = clamped;
            self.meta_dirty = true;
        }
        self.flush(now_ms)
    }

    pub fn ack_cloud(&mut self, cursor: u64, now_ms: u64) -> io::Result<()> {
        let clamped = cursor.min(self.head);
        if clamped > self.cloud_ack {
            self.cloud_ack = clamped;
            self.meta_dirty = true;
        }
        self.flush(now_ms)
    }
}

fn write_all_at(file: &File, data: &[u8], mut offset: u64) -> io::Result<()> {
    let mut written = 0usize;
    while written < data.len() {
        match file.write_at(&data[written..], offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short pwrite to history ring",
                ))
            }
            Ok(n) => {
                written += n;
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short pread from history ring",
                ))
            }
            Ok(n) => {
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn is_riding(state_enum: u8) -> bool {
    state_enum == STATE_READY_TO_DRIVE
}

fn sample_interval_ms(state_enum: u8) -> u64 {
    if is_riding(state_enum) {
        SAMPLE_RIDING_MS
    } else {
        SAMPLE_PARKED_MS
    }
}

fn flush_interval_ms(state_enum: u8) -> u64 {
    if is_riding(state_enum) {
        FLUSH_RIDING_MS
    } else {
        FLUSH_PARKED_MS
    }
}

// ------------------------------------------------------------ bus RPC codecs

pub fn encode_status(status: &HistoryStatus) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&status.oldest.to_le_bytes());
    out.extend_from_slice(&status.head.to_le_bytes());
    out.extend_from_slice(&status.cloud_ack.to_le_bytes());
    out.extend_from_slice(&status.phone_ack.to_le_bytes());
    out
}

pub fn decode_status(bytes: &[u8]) -> Result<HistoryStatus, String> {
    if bytes.len() != 32 {
        return Err(format!(
            "history.status reply must be 32 bytes, got {}",
            bytes.len()
        ));
    }
    let at = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
    Ok(HistoryStatus {
        oldest: at(0),
        head: at(8),
        cloud_ack: at(16),
        phone_ack: at(24),
    })
}

pub fn encode_read_request(cursor: u64, limit: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.extend_from_slice(&cursor.to_le_bytes());
    out.extend_from_slice(&limit.to_le_bytes());
    out
}

pub fn decode_read_request(bytes: &[u8]) -> Result<(u64, u16), String> {
    if bytes.len() != 10 {
        return Err(format!(
            "history.read request must be 10 bytes, got {}",
            bytes.len()
        ));
    }
    let cursor = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let limit = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
    Ok((cursor, limit))
}

pub fn encode_read_response(page: &HistoryPage) -> Vec<u8> {
    let mut out = Vec::with_capacity(33 + page.records.len());
    out.push(u8::from(page.gap));
    out.extend_from_slice(&page.cursor.to_le_bytes());
    out.extend_from_slice(&page.next.to_le_bytes());
    out.extend_from_slice(&page.head.to_le_bytes());
    out.extend_from_slice(&page.oldest.to_le_bytes());
    out.extend_from_slice(&page.records);
    out
}

pub fn decode_read_response(bytes: &[u8]) -> Result<HistoryPage, String> {
    if bytes.len() < 33 {
        return Err(format!("history.read reply too short: {}", bytes.len()));
    }
    let gap = match bytes[0] {
        0 => false,
        1 => true,
        other => return Err(format!("invalid gap flag {other}")),
    };
    let at = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
    let records = bytes[33..].to_vec();
    if !records.len().is_multiple_of(RECORD_LEN) {
        return Err(format!(
            "history.read records length {} is not a multiple of {RECORD_LEN}",
            records.len()
        ));
    }
    Ok(HistoryPage {
        gap,
        cursor: at(1),
        next: at(9),
        head: at(17),
        oldest: at(25),
        records,
    })
}

pub fn encode_cursor(cursor: u64) -> Vec<u8> {
    cursor.to_le_bytes().to_vec()
}

pub fn decode_cursor(bytes: &[u8]) -> Result<u64, String> {
    if bytes.len() != 8 {
        return Err(format!(
            "cursor payload must be 8 bytes, got {}",
            bytes.len()
        ));
    }
    Ok(u64::from_le_bytes(bytes[0..8].try_into().unwrap()))
}

#[cfg(test)]
#[path = "../tests/unit/history.rs"]
mod tests;
