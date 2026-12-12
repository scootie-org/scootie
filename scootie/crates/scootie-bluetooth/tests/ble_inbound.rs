//! Inbound telemetry: control-board and auxiliary battery frames, and the
//! retained clock (get/set/token plus trusted-time seeding).
//!
//! These run the service against a real in-process broker and a recording wire
//! double, the same seam the harness uses; only wall-clock and system-clock
//! writes are injected.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ test bus

struct TestBus {
    dir: PathBuf,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-inbound-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        let client = Client::connect(&socket).unwrap();
        TestBus { dir, client }
    }

    fn field(&mut self, key: StateKey, name: &str) -> Option<String> {
        let hash = self.client.state_get(key).unwrap();
        hash.get(name).map(|v| v.to_string())
    }

    fn faults(&mut self, group: &str) -> Vec<String> {
        let mut set = self
            .client
            .set_all(&format!("{group}:fault"))
            .expect("fault set");
        set.sort();
        set
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------ wire double

#[derive(Default)]
struct Wire {
    written: Vec<(u16, u16, Value)>,
    rx: VecDeque<Vec<u8>>,
}

impl Wire {
    fn count(&self, msg_type: u16, subtype_abs: u16) -> usize {
        self.written
            .iter()
            .filter(|(ty, sub, _)| *ty == msg_type && *sub == subtype_abs)
            .count()
    }
}

impl NrfLink for Wire {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.written.extend(decode_all(bytes));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn pace(&mut self, _ms: u64) {}
}

fn decode_all(bytes: &[u8]) -> Vec<(u16, u16, Value)> {
    let mut decoder = scootie_bluetooth::usock::Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    cbor::decode(&frame.payload)
        .expect("CBOR payload")
        .into_iter()
        .map(|e| (e.msg_type, e.subtype, e.value))
        .collect()
}

fn deliver(svc: &mut Service, bus: &mut Client, link: &mut Wire, msg_type: u16, payload: &[u8]) {
    svc.handle_frame((msg_type & 0xFF) as u8, payload, bus, link)
        .unwrap();
}

// ------------------------------------------------------------------ aux battery

#[test]
fn aux_battery_fields_reach_aux_battery() {
    let mut tb = TestBus::new("aux");
    let mut svc = Service::new(Config::default());
    let mut link = Wire::default();

    for (sub, value) in [
        (S_AUX_VOLTAGE, Value::U64(12_345)),
        (S_AUX_CHARGE, Value::U64(67)),
        (S_AUX_CHARGER_STATUS, Value::Text("charging".into())),
    ] {
        let payload = cbor::encode(T_AUX_BATTERY, sub, &value);
        deliver(&mut svc, &mut tb.client, &mut link, T_AUX_BATTERY, &payload);
    }

    assert_eq!(
        tb.field(StateKey::AuxBattery, "voltage").as_deref(),
        Some("12345")
    );
    assert_eq!(
        tb.field(StateKey::AuxBattery, "charge").as_deref(),
        Some("67")
    );
    assert_eq!(
        tb.field(StateKey::AuxBattery, "charge-status").as_deref(),
        Some("charging")
    );

    // A value of the wrong type writes nothing.
    let payload = cbor::encode(T_AUX_BATTERY, S_AUX_VOLTAGE, &Value::Text("nope".into()));
    deliver(&mut svc, &mut tb.client, &mut link, T_AUX_BATTERY, &payload);
    assert_eq!(
        tb.field(StateKey::AuxBattery, "voltage").as_deref(),
        Some("12345")
    );
}

// ------------------------------------------------------------------ power mux

#[test]
fn power_mux_state_reaches_power_mux_selected_input() {
    let mut tb = TestBus::new("mux");
    let mut svc = Service::new(Config::default());
    let mut link = Wire::default();

    // 0 selects the auxiliary pack, any other value the control board.
    for (raw, want) in [
        (Value::U64(0), "aux"),
        (Value::U64(1), "cb"),
        (Value::I64(2), "cb"),
    ] {
        let payload = cbor::encode(T_POWER_MUX, T_POWER_MUX, &raw);
        deliver(&mut svc, &mut tb.client, &mut link, T_POWER_MUX, &payload);
        assert_eq!(
            tb.field(StateKey::PowerMux, "selected-input").as_deref(),
            Some(want),
            "raw value {raw:?}"
        );
    }

    // A non-integer value is ignored, like `convertToInt`. Seed a known state
    // whose rendering differs from the "cb" fallback, then send a sentinel that
    // a broken handler would render: the stored field must stay untouched.
    let payload = cbor::encode(T_POWER_MUX, T_POWER_MUX, &Value::U64(0));
    deliver(&mut svc, &mut tb.client, &mut link, T_POWER_MUX, &payload);
    assert_eq!(
        tb.field(StateKey::PowerMux, "selected-input").as_deref(),
        Some("aux")
    );
    let payload = cbor::encode(T_POWER_MUX, T_POWER_MUX, &Value::Text("cb".into()));
    deliver(&mut svc, &mut tb.client, &mut link, T_POWER_MUX, &payload);
    assert_eq!(
        tb.field(StateKey::PowerMux, "selected-input").as_deref(),
        Some("aux"),
        "a non-integer must not overwrite the selected input"
    );
    assert_eq!(link.written.len(), 0, "no frame is sent back");
}

// ------------------------------------------------------------------ CB battery

#[test]
fn battery_info_status_and_protection_fields_reach_cb_battery() {
    let mut tb = TestBus::new("cbb");
    let mut svc = Service::new(Config::default());
    let mut link = Wire::default();

    let cases: &[(u16, Value, &str, &str)] = &[
        (S_CBB_CHARGE, Value::U64(150), "charge", "100"),
        (S_CBB_CURRENT, Value::I64(-1_250), "current", "-1250"),
        (
            S_CBB_REMAINING_CAPACITY,
            Value::U64(4_000),
            "remaining-capacity",
            "4000",
        ),
        (
            S_CBB_FULL_CAPACITY,
            Value::U64(5_000),
            "full-capacity",
            "5000",
        ),
        (
            S_CBB_CELL_VOLTAGE,
            Value::U64(4_123),
            "cell-voltage",
            "4123",
        ),
        (S_CBB_TEMPERATURE, Value::I64(235), "temperature", "235"),
        (S_CBB_CYCLE_COUNT, Value::U64(42), "cycle-count", "42"),
        (
            S_CBB_TIME_TO_EMPTY,
            Value::U64(3_600),
            "time-to-empty",
            "3600",
        ),
        (
            S_CBB_TIME_TO_FULL,
            Value::U64(1_800),
            "time-to-full",
            "1800",
        ),
        (
            S_CBB_STATE_OF_HEALTH,
            Value::U64(98),
            "state-of-health",
            "98",
        ),
        (
            S_CBB_UNIQUE_ID,
            Value::Text("uid-1".into()),
            "unique-id",
            "uid-1",
        ),
        (
            S_CBB_SERIAL_NUMBER,
            Value::Text("SN7".into()),
            "serial-number",
            "SN7",
        ),
        (S_CBB_PART_NUMBER, Value::U64(5), "part-number", "MAX17301"),
        (S_CBB_PRESENT, Value::U64(1), "present", "true"),
        (
            S_CBB_CHARGE_STATUS,
            Value::U64(1),
            "charge-status",
            "charging",
        ),
    ];
    for (sub, value, _, _) in cases {
        let payload = cbor::encode(T_BATTERY_INFO, *sub, value);
        deliver(
            &mut svc,
            &mut tb.client,
            &mut link,
            T_BATTERY_INFO,
            &payload,
        );
    }
    for (_, _, field, want) in cases {
        assert_eq!(
            tb.field(StateKey::CbBattery, field).as_deref(),
            Some(*want),
            "cb-battery.{field}"
        );
    }

    // Unknown part numbers keep their raw value.
    let payload = cbor::encode(T_BATTERY_INFO, S_CBB_PART_NUMBER, &Value::U64(9));
    deliver(
        &mut svc,
        &mut tb.client,
        &mut link,
        T_BATTERY_INFO,
        &payload,
    );
    assert_eq!(
        tb.field(StateKey::CbBattery, "part-number").as_deref(),
        Some("MAX1730X (9)")
    );

    // Status word: the first matching alert bit wins and supersedes the last.
    let status = |svc: &mut Service, bus: &mut Client, link: &mut Wire, bits: u64| {
        let payload = cbor::encode(T_BATTERY_INFO, S_CBB_STATUS, &Value::U64(bits));
        deliver(svc, bus, link, T_BATTERY_INFO, &payload);
    };
    status(&mut svc, &mut tb.client, &mut link, CBB_STATUS_VOLT_MAX);
    assert_eq!(tb.faults("cb-battery"), vec!["alert:3"]);
    status(&mut svc, &mut tb.client, &mut link, CBB_STATUS_CURR_MIN);
    assert_eq!(tb.faults("cb-battery"), vec!["alert:0"]);
    // A status word outside the alert mask clears it.
    status(&mut svc, &mut tb.client, &mut link, 1 << 1);
    assert!(tb.faults("cb-battery").is_empty());
    status(&mut svc, &mut tb.client, &mut link, CBB_STATUS_SOC_MIN);
    assert_eq!(tb.faults("cb-battery"), vec!["alert:6"]);
    status(&mut svc, &mut tb.client, &mut link, 0);
    assert!(tb.faults("cb-battery").is_empty());

    // Protection status: discharge outranks charge, die-hot counts as both.
    let protect = |svc: &mut Service, bus: &mut Client, link: &mut Wire, bits: u64| {
        let payload = cbor::encode(T_BATTERY_INFO, S_CBB_PROTECTION_STATUS, &Value::U64(bits));
        deliver(svc, bus, link, T_BATTERY_INFO, &payload);
    };
    protect(&mut svc, &mut tb.client, &mut link, CBB_PROT_OVP);
    assert_eq!(tb.faults("cb-battery"), vec!["fault:1"]);
    protect(&mut svc, &mut tb.client, &mut link, CBB_PROT_DIEHOT);
    assert_eq!(tb.faults("cb-battery"), vec!["fault:0"]);
    protect(&mut svc, &mut tb.client, &mut link, 0);
    assert!(tb.faults("cb-battery").is_empty());

    // Battery status word drives the FET fault codes.
    let batt = |svc: &mut Service, bus: &mut Client, link: &mut Wire, bits: u64| {
        let payload = cbor::encode(T_BATTERY_INFO, S_CBB_BATT_STATUS, &Value::U64(bits));
        deliver(svc, bus, link, T_BATTERY_INFO, &payload);
    };
    batt(&mut svc, &mut tb.client, &mut link, CBB_BATT_CHG_FET_FAIL);
    assert_eq!(tb.faults("cb-battery"), vec!["fault:2"]);
    batt(&mut svc, &mut tb.client, &mut link, CBB_BATT_FET_FAIL_OPEN);
    assert_eq!(tb.faults("cb-battery"), vec!["fault:4"]);
    batt(&mut svc, &mut tb.client, &mut link, 0);
    assert!(tb.faults("cb-battery").is_empty());
}

// ------------------------------------------------------------------ RTC

const TEST_NOW: i64 = 1_750_000_000;
const REPLY_DELAY: u64 = 60;

struct Rig {
    tb: TestBus,
    svc: Service,
    link: Wire,
    clock: Rc<RefCell<Vec<i64>>>,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        Rig::new_at(tag, TEST_NOW)
    }

    fn new_at(tag: &str, epoch: i64) -> Rig {
        let mut svc = Service::new(Config::default());
        svc.set_epoch_source(move || epoch);
        let clock = Rc::new(RefCell::new(Vec::new()));
        let sink = clock.clone();
        svc.set_clock_setter(move |epoch| {
            sink.borrow_mut().push(epoch);
            Ok(())
        });
        Rig {
            tb: TestBus::new(tag),
            svc,
            link: Wire::default(),
            clock,
        }
    }

    fn reply(&mut self, token: u64, value: Value) {
        let payload = cbor::encode_entries(
            T_RTC,
            &[(S_RTC_GET, value), (S_RTC_TOKEN, Value::U64(token))],
        );
        deliver(
            &mut self.svc,
            &mut self.tb.client,
            &mut self.link,
            T_RTC,
            &payload,
        );
    }

    fn clock_calls(&self) -> Vec<i64> {
        self.clock.borrow().clone()
    }
}

#[test]
fn rtc_get_request_carries_the_token_and_the_reply_round_trips() {
    let mut rig = Rig::new("rtc-token");
    rig.svc.set_rtc_token(77);
    rig.svc.request_rtc(&mut rig.link);

    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_TOKEN), 1);
    let (ty, _, value) = rig
        .link
        .written
        .iter()
        .find(|(_, sub, _)| *sub == T_RTC + S_RTC_GET)
        .cloned()
        .unwrap();
    assert_eq!(ty, T_RTC);
    assert_eq!(value, Value::Null);
    let token = rig
        .link
        .written
        .iter()
        .find(|(_, sub, _)| *sub == T_RTC + S_RTC_TOKEN)
        .map(|(_, _, v)| v.clone())
        .unwrap();
    assert_eq!(token, Value::U64(77));

    rig.reply(77, Value::U64(TEST_NOW as u64 + REPLY_DELAY));
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + REPLY_DELAY as i64]);

    // A duplicate reply is ignored: the request is no longer pending.
    rig.reply(77, Value::U64(TEST_NOW as u64 + REPLY_DELAY + 10));
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + REPLY_DELAY as i64]);
}

#[test]
fn rtc_stale_and_expired_replies_are_ignored() {
    let mut rig = Rig::new("rtc-stale");

    // A reply to a stale token changes nothing.
    rig.svc.set_rtc_token(1);
    rig.svc.request_rtc(&mut rig.link);
    rig.svc.set_rtc_token(2);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(1, Value::U64(TEST_NOW as u64 + REPLY_DELAY));
    assert!(rig.clock_calls().is_empty());
    rig.reply(2, Value::U64(TEST_NOW as u64 + REPLY_DELAY));
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + REPLY_DELAY as i64]);

    // Past the response window the pending request dies.
    let mut tb = std::mem::replace(&mut rig.tb, TestBus::new("rtc-stale-unused"));
    let mut link = std::mem::take(&mut rig.link);
    rig.svc.set_rtc_token(3);
    rig.svc.request_rtc(&mut link);
    rig.svc
        .advance_to(RTC_RESPONSE_WINDOW_MS + 1, &mut tb.client, &mut link);
    rig.svc.expire_rtc_request();
    let payload = cbor::encode_entries(
        T_RTC,
        &[
            (S_RTC_GET, Value::U64(TEST_NOW as u64 + 500)),
            (S_RTC_TOKEN, Value::U64(3)),
        ],
    );
    rig.svc
        .handle_frame((T_RTC & 0xFF) as u8, &payload, &mut tb.client, &mut link)
        .unwrap();
    assert_eq!(
        rig.clock_calls(),
        vec![TEST_NOW + REPLY_DELAY as i64],
        "late reply must not move the clock"
    );
}

#[test]
fn rtc_invalid_clocks_never_overwrite_the_system_clock() {
    let mut rig = Rig::new("rtc-invalid");
    // Five calendar years ahead of 2025-06-15T15:06:40Z, not a 5*365-day offset.
    let holdover = 1_907_766_400;

    for bad in [
        (RTC_PLAUSIBLE_FROM - 1) as u64,
        TEST_NOW as u64,       // not newer
        (TEST_NOW - 1) as u64, // rollback
        (holdover + 1) as u64, // beyond the corruption bound
    ] {
        rig.svc.set_rtc_token(bad | 1);
        rig.svc.request_rtc(&mut rig.link);
        rig.reply(bad | 1, Value::U64(bad));
    }
    // Wrong value types and malformed maps are rejected too.
    rig.svc.set_rtc_token(9);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(9, Value::Text("soon".into()));
    rig.svc.set_rtc_token(10);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(10, Value::Null);
    rig.svc.set_rtc_token(11);
    rig.svc.request_rtc(&mut rig.link);
    let malformed = cbor::encode(T_RTC, S_RTC_GET, &Value::U64(TEST_NOW as u64 + REPLY_DELAY));
    deliver(
        &mut rig.svc,
        &mut rig.tb.client,
        &mut rig.link,
        T_RTC,
        &malformed,
    );

    assert!(rig.clock_calls().is_empty());
}

#[test]
fn trusted_clock_seed_reaches_the_retained_clock() {
    let mut rig = Rig::new("rtc-seed");

    assert!(rig
        .svc
        .seed_trusted_clock(TEST_NOW, "test clock", &mut rig.link));
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
    let (_, _, value) = rig
        .link
        .written
        .iter()
        .find(|(_, sub, _)| *sub == T_RTC + S_RTC_SET)
        .cloned()
        .unwrap();
    assert_eq!(value, Value::U64(TEST_NOW as u64));

    // An implausible clock never seeds the nRF.
    assert!(!rig
        .svc
        .seed_trusted_clock(RTC_PLAUSIBLE_FROM - 1, "bad clock", &mut rig.link));
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);

    // The monitor seeds once on a new GPS confirmation, not on every poll.
    rig.svc
        .sync_trusted_time(Some("gps-1"), false, &mut rig.link);
    rig.svc
        .sync_trusted_time(Some("gps-1"), false, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 2);
    rig.svc
        .sync_trusted_time(Some("gps-2"), false, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 3);

    // NTP seeds on the untrusted -> trusted transition only.
    rig.svc.sync_trusted_time(None, true, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 4);
    rig.svc.sync_trusted_time(None, true, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 4);
}

#[test]
fn explicit_time_sets_the_clock_and_seeds_the_retained_clock() {
    let mut rig = Rig::new("rtc-explicit");
    rig.svc
        .set_system_time(&(TEST_NOW + 3600).to_string(), &mut rig.link)
        .unwrap();
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + 3600]);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
    let err = rig
        .svc
        .set_system_time("not-a-time", &mut rig.link)
        .unwrap_err();
    assert!(
        err.contains("invalid timestamp") && !err.contains("strconv.ParseInt"),
        "expected clean Rust error formatting, got: {err}"
    );
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + 3600]);
}

// The holdover bound is five calendar years ahead, so the 2024-02-29 leap day
// normalizes forward to 2029-03-01.

#[test]
fn retained_clock_holdover_is_calendar_exact_across_the_new_year() {
    let mut rig = Rig::new_at("rtc-bound-new-year", 1_735_689_600); // 2025-01-01Z

    rig.svc.set_rtc_token(1);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(1, Value::U64(1_893_456_001)); // 2030-01-01T00:00:01Z
    assert!(rig.clock_calls().is_empty(), "one second past the bound");

    rig.svc.set_rtc_token(2);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(2, Value::U64(1_893_456_000)); // 2030-01-01T00:00:00Z
    assert_eq!(rig.clock_calls(), vec![1_893_456_000]);
}

#[test]
fn retained_clock_holdover_normalizes_the_leap_day() {
    let mut rig = Rig::new_at("rtc-bound-leap", 1_709_164_800); // 2024-02-29Z

    rig.svc.set_rtc_token(1);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(1, Value::U64(1_867_017_601)); // 2029-03-01T00:00:01Z
    assert!(rig.clock_calls().is_empty(), "one second past the bound");

    rig.svc.set_rtc_token(2);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(2, Value::U64(1_867_017_600)); // 2029-03-01T00:00:00Z
    assert_eq!(rig.clock_calls(), vec![1_867_017_600]);

    // A 2028-02-29 (leap target) stays on the leap day.
    let mut rig = Rig::new_at("rtc-bound-leap-target", 1_709_164_800);
    rig.svc.set_rtc_token(1);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(1, Value::U64(1_835_395_200)); // 2028-02-29Z
    assert_eq!(rig.clock_calls(), vec![1_835_395_200]);
}

#[test]
fn retained_clock_plausibility_floor_is_exact() {
    // The floor only shows in an applied reply when the clock is below it.
    let mut rig = Rig::new_at("rtc-floor", RTC_PLAUSIBLE_FROM - 1);

    rig.svc.set_rtc_token(1);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(1, Value::U64((RTC_PLAUSIBLE_FROM - 1) as u64));
    assert!(rig.clock_calls().is_empty(), "below the floor");

    rig.svc.set_rtc_token(2);
    rig.svc.request_rtc(&mut rig.link);
    rig.reply(2, Value::U64(RTC_PLAUSIBLE_FROM as u64));
    assert_eq!(rig.clock_calls(), vec![RTC_PLAUSIBLE_FROM]);

    assert!(rig
        .svc
        .seed_trusted_clock(RTC_PLAUSIBLE_FROM, "floor", &mut rig.link));
    assert!(!rig
        .svc
        .seed_trusted_clock(RTC_PLAUSIBLE_FROM - 1, "below floor", &mut rig.link));
}
