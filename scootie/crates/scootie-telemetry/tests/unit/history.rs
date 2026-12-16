use super::*;
use crate::json::{Json, JsonObject};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "scootie-telemetry-history-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn collected(fields: &[(&str, &str, &str)]) -> Json {
    let mut root = Json::obj();
    for (wire, field, value) in fields {
        let inner = match root.get(wire) {
            Some(Json::Object(map)) => Json::Object(map.clone()),
            _ => Json::obj(),
        };
        root = root.set(wire, inner.set(field, Json::str(*value)));
    }
    root
}

fn open(dir: &TempDir, boot_id: u32) -> History {
    History::open(HistoryConfig {
        data_dir: dir.0.clone(),
        boot_id,
    })
    .unwrap()
}

fn fill_sample(history: &mut History, now: u64, state: &str, marker: u32) -> u64 {
    let sample = HistorySample {
        speed_kmh: marker as f32,
        wall_ms: marker as i64,
        ..HistorySample::default()
    };
    history
        .record_sample(now, state, sample, marker as i64, marker as u64 * 1000)
        .unwrap()
}

#[test]
fn record_roundtrip_and_all_fields() {
    let state = collected(&[
        ("vehicle", "state", "ready-to-drive"),
        ("engine-ecu", "corrected-speed", "12.5"),
        ("engine-ecu", "speed", "10"),
        ("engine-ecu", "max-speed-kmh", "45"),
        ("engine-ecu", "power", "250000"),
        ("engine-ecu", "odometer", "123456"),
        ("engine-ecu", "temperature", "31"),
        ("gps", "fix", "3d"),
        ("gps", "latitude", "52.1234567"),
        ("gps", "longitude", "4.2345678"),
        ("battery:0", "present", "true"),
        ("battery:0", "charge", "80"),
        ("battery:1", "present", "true"),
        ("battery:1", "charge", "60"),
        ("aux-battery", "charge", "88"),
        ("cb-battery", "charge", "92"),
        ("scooter", "temperature", "22.5"),
    ]);
    let sample = HistorySample::from_collected(&state, true, 1_700_000_000_123, 123_456_000);
    assert_eq!(sample.boottime_s, 123_456);
    assert_eq!(sample.wall_ms, 1_700_000_000_123);
    assert_eq!(sample.odometer_m, 123_456);
    assert_eq!(sample.speed_kmh, 12.5);
    assert_eq!(sample.max_speed_kmh, 45.0);
    assert_eq!(sample.power_w, 250.0);
    assert_eq!(sample.battery_pct, 70);
    assert_eq!(sample.pack0_pct, 80);
    assert_eq!(sample.pack1_pct, 60);
    assert_eq!(sample.aux_pct, 88);
    assert_eq!(sample.cb_pct, 92);
    assert_eq!(sample.lat_e7, 521_234_567);
    assert_eq!(sample.lng_e7, 42_345_678);
    assert_eq!(sample.motor_temp_deci_c, 310);
    assert_eq!(sample.ambient_temp_deci_c, 225);
    assert_eq!(sample.state, STATE_READY_TO_DRIVE);
    assert_eq!(sample.flags, FLAG_CLOCK_TRUSTED);
    assert_eq!(sample.encode().len(), RECORD_LEN);
    assert_eq!(HistorySample::decode(&sample.encode()).unwrap(), sample);

    let dir = TempDir::new("fields");
    let mut history = open(&dir, 0x01020304);
    history
        .record_sample(0, "ready-to-drive", sample, 1_700_000_000_123, 123_456_000)
        .unwrap();
    let page = history.read_page(0, 28, 1).unwrap();
    assert_eq!(page.count(), 1);
    let decoded = HistorySample::decode(&page.records).unwrap();
    assert_eq!(decoded.boot_id, 0x01020304);
    assert_eq!(decoded.boot_seq, 0);
    assert_eq!(decoded.sample_id(), "01020304-0");
    assert_eq!(decoded.speed_kmh, 12.5);
    assert_eq!(decoded.state, STATE_READY_TO_DRIVE);
    assert_eq!(decoded.flags, FLAG_CLOCK_TRUSTED);
}

#[test]
fn unknown_fields_use_contract_sentinels() {
    let state = collected(&[
        ("vehicle", "state", "waiting-seatbox"),
        ("battery:0", "present", "false"),
        ("battery:0", "charge", "80"),
        ("gps", "fix", "none"),
        ("gps", "latitude", "52.1"),
        ("gps", "longitude", "4.2"),
    ]);
    let sample = HistorySample::from_collected(&state, false, 5, 0);
    assert!(sample.speed_kmh.is_nan());
    assert!(sample.max_speed_kmh.is_nan());
    assert!(sample.power_w.is_nan());
    assert_eq!(sample.battery_pct, UNKNOWN_PCT);
    assert_eq!(sample.pack0_pct, UNKNOWN_PCT);
    assert_eq!(sample.pack1_pct, UNKNOWN_PCT);
    assert_eq!(sample.aux_pct, UNKNOWN_PCT);
    assert_eq!(sample.cb_pct, UNKNOWN_PCT);
    assert_eq!(sample.lat_e7, UNKNOWN_LAT_E7);
    assert_eq!(sample.lng_e7, UNKNOWN_LAT_E7);
    assert_eq!(sample.motor_temp_deci_c, UNKNOWN_TEMP_DECI_C);
    assert_eq!(sample.ambient_temp_deci_c, UNKNOWN_TEMP_DECI_C);
    assert_eq!(sample.state, STATE_OTHER);
    assert_eq!(sample.flags, 0);

    assert_eq!(state_from_wire("parked"), STATE_PARKED);
    assert_eq!(state_from_wire("stand-by"), STATE_STAND_BY);
    assert_eq!(state_from_wire("hop-on"), STATE_HOP_ON);
    assert_eq!(state_from_wire("hop-on-learning"), STATE_HOP_ON_LEARNING);
    assert_eq!(state_from_wire("hibernating"), STATE_HIBERNATING);
    assert_eq!(state_from_wire(""), STATE_UNKNOWN);
    assert!(clock_trusted(Some("gps"), Some("2025-01-01T00:00:00Z")));
    assert!(clock_trusted(Some("ble"), Some("stamp")));
    assert!(!clock_trusted(Some("gps"), Some("")));
    assert!(!clock_trusted(Some("manual"), Some("stamp")));
}

#[test]
fn ring_wrap_and_gap_detection() {
    let dir = TempDir::new("wrap");
    let mut history = open(&dir, 0xabcdef01);
    let total = SLOT_COUNT + 3;
    for seq in 0..total {
        fill_sample(&mut history, seq * 1_000, "parked", seq as u32);
    }
    assert_eq!(history.head(), total);
    assert_eq!(history.oldest(), 3);

    let page = history.read_page(0, 28, total * 1_000).unwrap();
    assert!(page.gap);
    assert_eq!(page.cursor, 3);
    assert_eq!(page.next, 31);
    assert_eq!(page.head, total);
    assert_eq!(page.oldest, 3);
    assert_eq!(page.count(), 28);
    let first = HistorySample::decode(&page.records).unwrap();
    assert_eq!(first.boot_seq, 3);
    let last = HistorySample::decode(&page.records[27 * RECORD_LEN..]).unwrap();
    assert_eq!(last.boot_seq, 30);

    // A read crossing the end of the ring wraps to slot 0.
    let wrap_start = SLOT_COUNT - 2;
    let wrapped = history.read_page(wrap_start, 5, total * 1_000).unwrap();
    assert!(!wrapped.gap);
    assert_eq!(wrapped.cursor, wrap_start);
    assert_eq!(wrapped.next, wrap_start + 5);
    assert_eq!(wrapped.count(), 5);
    for i in 0..5u64 {
        let record = HistorySample::decode(&wrapped.records[i as usize * RECORD_LEN..]).unwrap();
        assert_eq!(u64::from(record.boot_seq), wrap_start + i);
    }

    let empty = history.read_page(total, 28, total * 1_000).unwrap();
    assert!(!empty.gap);
    assert_eq!(empty.cursor, total);
    assert_eq!(empty.next, total);
    assert_eq!(empty.count(), 0);

    let future = history.read_page(total + 10, 28, total * 1_000).unwrap();
    assert!(future.gap);
    assert_eq!(future.cursor, total);
    assert_eq!(future.next, total);
    assert_eq!(future.count(), 0);
}

#[test]
fn ack_cleanup_advances_oldest_and_persists() {
    let dir = TempDir::new("ack");
    let mut history = open(&dir, 0x55aa55aa);
    for seq in 0..10 {
        fill_sample(&mut history, seq * 1000, "parked", seq as u32);
    }
    history.flush(10_000).unwrap();
    assert_eq!(history.status().oldest, 0);

    history.ack_phone(5, 11_000).unwrap();
    assert_eq!(history.status().phone_ack, 5);
    assert_eq!(history.status().oldest, 5);
    history.ack_phone(3, 12_000).unwrap();
    assert_eq!(history.status().phone_ack, 5);
    history.ack_cloud(8, 13_000).unwrap();
    assert_eq!(history.status().cloud_ack, 8);
    assert_eq!(history.status().oldest, 8);

    let page = history.read_page(0, 28, 14_000).unwrap();
    assert!(page.gap);
    assert_eq!(page.cursor, 8);
    assert_eq!(page.count(), 2);
    assert_eq!(HistorySample::decode(&page.records).unwrap().boot_seq, 8);

    history.ack_phone(999, 15_000).unwrap();
    assert_eq!(history.status().phone_ack, 10);
    assert_eq!(history.status().oldest, 10);

    drop(history);
    let mut reopened = open(&dir, 0x55aa55aa);
    let status = reopened.status();
    assert_eq!(status.head, 10);
    assert_eq!(status.cloud_ack, 8);
    assert_eq!(status.phone_ack, 10);
    assert_eq!(status.oldest, 10);
    assert!(reopened.read_page(0, 28, 16_000).unwrap().gap);
}

#[test]
fn buffered_tail_is_lost_on_crash_but_flushed_data_survives() {
    let dir = TempDir::new("crash");
    {
        let mut history = open(&dir, 0x11223344);
        fill_sample(&mut history, 0, "parked", 1);
        fill_sample(&mut history, 1000, "parked", 2);
        assert_eq!(history.pending_len(), 2);
        // dropped without flush: the RAM tail never reaches disk or metadata.
    }
    {
        let mut reopened = open(&dir, 0x11223344);
        assert_eq!(reopened.head(), 0);
        assert_eq!(reopened.read_page(0, 28, 10).unwrap().count(), 0);
        fill_sample(&mut reopened, 0, "parked", 3);
        fill_sample(&mut reopened, 1000, "parked", 4);
        reopened.flush(2000).unwrap();
        assert_eq!(reopened.head(), 2);
    }
    // Simulate a torn write past the persisted metadata head: the metadata
    // head remains authoritative and the tail is not visible.
    let history = open(&dir, 0x11223344);
    assert_eq!(history.head(), 2);
    let extra = HistorySample {
        boot_seq: 99,
        ..HistorySample::default()
    }
    .encode();
    let ring = OpenOptions::new()
        .write(true)
        .open(&history.ring_path)
        .unwrap();
    ring.write_all_at(&extra, 2 * RECORD_LEN as u64).unwrap();
    ring.sync_data().unwrap();
    drop(history);

    let mut reopened = open(&dir, 0x11223344);
    assert_eq!(reopened.head(), 2);
    let page = reopened.read_page(0, 28, 3000).unwrap();
    assert_eq!(page.count(), 2);
    assert_eq!(HistorySample::decode(&page.records).unwrap().boot_seq, 0);
    assert_eq!(
        HistorySample::decode(&page.records[RECORD_LEN..])
            .unwrap()
            .boot_seq,
        1
    );

    let meta = fs::read_to_string(reopened.meta_path()).unwrap();
    let json: Json = serde_json::from_str(&meta).unwrap();
    assert_eq!(json.get("head").and_then(Json::as_u64), Some(2));
    assert_eq!(json.get("next_seq").and_then(Json::as_u64), Some(2));
    assert_eq!(json.get("cloud_ack").and_then(Json::as_u64), Some(0));
    assert_eq!(json.get("phone_ack").and_then(Json::as_u64), Some(0));
    assert_eq!(reopened.ring_path().metadata().unwrap().len(), RING_BYTES);
}

#[test]
fn cadence_is_riding_30s_parked_300s_and_transition_immediate() {
    let dir = TempDir::new("cadence");
    let mut history = open(&dir, 7);
    assert_eq!(history.next_deadline(), None);
    assert_eq!(history.sample_due(0, "parked"), Some(SampleDue::Initial));
    fill_sample(&mut history, 0, "parked", 1);
    assert_eq!(history.next_deadline(), Some(SAMPLE_PARKED_MS));
    assert_eq!(history.sample_due(299_999, "parked"), None);
    assert_eq!(
        history.sample_due(300_000, "parked"),
        Some(SampleDue::Cadence)
    );
    fill_sample(&mut history, 300_000, "parked", 2);
    assert_eq!(history.next_deadline(), Some(600_000));

    assert_eq!(
        history.sample_due(310_000, "ready-to-drive"),
        Some(SampleDue::Transition)
    );
    fill_sample(&mut history, 310_000, "ready-to-drive", 3);
    assert_eq!(history.next_deadline(), Some(340_000));
    assert_eq!(history.sample_due(339_999, "ready-to-drive"), None);
    assert_eq!(
        history.sample_due(340_000, "ready-to-drive"),
        Some(SampleDue::Cadence)
    );
    assert!(!history.flush_due(609_999));
    assert!(history.flush_due(610_000));
    fill_sample(&mut history, 340_000, "ready-to-drive", 4);
    assert_eq!(history.next_deadline(), Some(370_000));
    history.flush(610_000).unwrap();
    assert_eq!(history.next_deadline(), Some(370_000));
    assert!(!history.flush_due(909_999));
    assert!(history.flush_due(910_000));

    fill_sample(&mut history, 370_000, "parked", 5);
    assert_eq!(
        history.sample_due(669_999, "parked"),
        None,
        "parked cadence must be 300 s"
    );
    assert_eq!(
        history.sample_due(670_000, "parked"),
        Some(SampleDue::Cadence)
    );
}

#[test]
fn bus_rpc_binary_payloads_round_trip() {
    let status = HistoryStatus {
        oldest: 1,
        head: 2,
        cloud_ack: 3,
        phone_ack: 4,
    };
    assert_eq!(decode_status(&encode_status(&status)).unwrap(), status);

    let req = encode_read_request(42, 28);
    assert_eq!(req.len(), 10);
    assert_eq!(decode_read_request(&req).unwrap(), (42, 28));

    let page = HistoryPage {
        gap: true,
        cursor: 5,
        next: 6,
        head: 10,
        oldest: 4,
        records: vec![7u8; RECORD_LEN],
    };
    assert_eq!(
        decode_read_response(&encode_read_response(&page)).unwrap(),
        page
    );

    assert_eq!(decode_cursor(&encode_cursor(99)).unwrap(), 99);
    assert!(decode_status(&[0; 31]).is_err());
    assert!(decode_read_request(&[0; 9]).is_err());
    assert!(decode_cursor(&[0; 7]).is_err());
}
