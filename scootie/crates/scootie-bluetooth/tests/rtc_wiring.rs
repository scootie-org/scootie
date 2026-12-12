//! RTC wiring: the retained-clock request at negotiation completion, its
//! invalidation on re-init, the trusted-time monitor cadence, and the inbound
//! `SYSTEM_TIME` set.
//!
//! The service runs against a real in-process broker and a recording wire; the
//! virtual clock drives negotiation and the monitor exactly as the run loop
//! does.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::service::{parse_ntp_tracking, pseudo_ntp_reference};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

const TEST_NOW: i64 = 1_750_000_000;

// ------------------------------------------------------------------ fixture

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("scootie-bt-rtc-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Records every frame the service writes, plus the reopens it requested.
#[derive(Default)]
struct Wire {
    raw: Vec<Vec<u8>>,
    rx: VecDeque<Vec<u8>>,
    reopens: Vec<u32>,
}

impl Wire {
    fn entries(&self) -> Vec<(u16, u16, Value)> {
        let mut decoder = scootie_bluetooth::usock::Decoder::new();
        let mut out = Vec::new();
        for raw in &self.raw {
            let mut frames = Vec::new();
            decoder.push(raw, &mut frames);
            for f in frames {
                if let Ok(entries) = cbor::decode(&f.payload) {
                    out.extend(
                        entries
                            .into_iter()
                            .map(|e| (e.msg_type, e.subtype, e.value)),
                    );
                }
            }
        }
        out
    }

    fn count(&self, msg_type: u16, subtype: u16) -> usize {
        self.entries()
            .iter()
            .filter(|(ty, sub, _)| *ty == msg_type && *sub == subtype)
            .count()
    }

    fn value(&self, msg_type: u16, subtype: u16) -> Option<Value> {
        self.entries()
            .into_iter()
            .rev()
            .find(|(ty, sub, _)| *ty == msg_type && *sub == subtype)
            .map(|(_, _, v)| v)
    }

    fn clear(&mut self) {
        self.raw.clear();
    }
}

impl NrfLink for Wire {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.raw.push(bytes.to_vec());
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

struct Rig {
    bus: Client,
    svc: Service,
    link: Wire,
    clock: Rc<RefCell<Vec<i64>>>,
    _dir: TempDir,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = TempDir::new(tag);
        let socket = dir.0.join("bus.sock");
        let listener = UnixListener::bind(&socket).expect("bind bus socket");
        let broker = Arc::new(Broker::new(Schema::load(), dir.0.join("settings.toml")));
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(broker, listener);
        });
        let bus = Client::connect(&socket).expect("connect broker");

        let mut svc = Service::new(Config::default());
        svc.set_epoch_source(|| TEST_NOW);
        // Hermetic default: tests never read the build host's live `chronyd`.
        svc.set_ntp_probe(|| false);
        let clock = Rc::new(RefCell::new(Vec::new()));
        let sink = clock.clone();
        svc.set_clock_setter(move |epoch| {
            sink.borrow_mut().push(epoch);
            Ok(())
        });
        Rig {
            bus,
            svc,
            link: Wire::default(),
            clock,
            _dir: dir,
        }
    }

    fn start(&mut self) {
        self.svc
            .start(0, &mut self.bus, &mut self.link)
            .expect("start");
        self.link.clear();
    }

    fn advance(&mut self, now_ms: u64) {
        self.svc.advance_to(now_ms, &mut self.bus, &mut self.link);
    }

    /// Write the modem-service `clock` hash the monitor samples.
    fn set_clock(&mut self, source: &str, synced_at: &str) {
        self.bus
            .state_push(
                StateKey::Clock,
                &[
                    ("source".to_string(), Val::Text(source.to_string())),
                    ("synced-at".to_string(), Val::Text(synced_at.to_string())),
                ],
            )
            .expect("write clock");
    }

    fn link_msg(&mut self, relative: u16, value: Value) {
        let payload = cbor::encode(T_LINK, relative, &value);
        self.svc
            .handle_frame(T_LINK as u8, &payload, &mut self.bus, &mut self.link)
            .unwrap();
    }

    fn rtc_reply(&mut self, token: u64, epoch: i64) {
        let payload = cbor::encode_entries(
            T_RTC,
            &[
                (S_RTC_GET, Value::U64(epoch as u64)),
                (S_RTC_TOKEN, Value::U64(token)),
            ],
        );
        self.svc
            .handle_frame(T_RTC as u8, &payload, &mut self.bus, &mut self.link)
            .unwrap();
    }

    fn rtc_token(&self) -> u64 {
        match self.link.value(T_RTC, T_RTC + S_RTC_TOKEN) {
            Some(Value::U64(v)) => v,
            other => panic!("no retained-clock token written: {other:?}"),
        }
    }

    fn clock_calls(&self) -> Vec<i64> {
        self.clock.borrow().clone()
    }

    fn segment(&mut self) {
        self.link_msg(S_LINK_CAPS, Value::U64(LINK_CAP_BAUD_1M as u64));
        self.link_msg(S_LINK_BAUD_SET, Value::U64(LINK_BAUD_FAST as u64));
        let nonce = self
            .link
            .value(T_LINK, T_LINK + S_LINK_PING)
            .and_then(|v| v.as_u64())
            .expect("PING written");
        self.link_msg(S_LINK_PING, Value::U64(nonce));
    }
}

// ------------------------------------------------------- negotiation complete

#[test]
fn rtc_requested_once_when_no_caps_arrive() {
    let mut rig = Rig::new("no-caps");
    rig.start();
    for t in [600, 900, 1_200] {
        rig.advance(t);
    }
    assert_eq!(rig.link.count(T_LINK, T_LINK + S_LINK_CAPS), 2);
    assert_eq!(
        rig.link.count(T_RTC, T_RTC + S_RTC_GET),
        1,
        "a completed (115200-only firmware) negotiation requests the clock once"
    );
    rig.advance(1_000);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
}

#[test]
fn rtc_requested_once_when_firmware_lacks_the_fast_baud() {
    let mut rig = Rig::new("no-1m");
    rig.start();
    rig.link_msg(S_LINK_CAPS, Value::U64(0));
    rig.advance(10);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
    rig.advance(5_000);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
}

#[test]
fn rtc_requested_once_on_successful_upshift() {
    let mut rig = Rig::new("upshift-ok");
    rig.start();
    rig.segment();
    rig.advance(10);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
    rig.advance(11);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
}

#[test]
fn rtc_requested_once_when_the_upshift_fails() {
    let mut rig = Rig::new("upshift-fail");
    rig.start();
    rig.link_msg(S_LINK_CAPS, Value::U64(LINK_CAP_BAUD_1M as u64));
    rig.link_msg(S_LINK_BAUD_SET, Value::U64(LINK_BAUD_FAST as u64));
    // Let every PING retry expire (20 retries × 200 ms); the manager downshifts and finishes.
    for i in 0..25 {
        rig.advance(500 + i * 200);
    }
    assert_eq!(
        rig.link.count(T_RTC, T_RTC + S_RTC_GET),
        1,
        "a failed upshift still completes the negotiation"
    );
    rig.advance(6_000);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
}

#[test]
fn rtc_requested_again_when_already_fast_negotiation_completes() {
    let mut rig = Rig::new("already-fast");
    rig.start();
    rig.segment();
    rig.advance(10);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
    rig.svc
        .link_manager_mut()
        .start_negotiation(20, &mut rig.link);
    rig.advance(20);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 2);
}

#[test]
fn no_rtc_request_while_negotiation_is_in_flight_or_stopped() {
    let mut rig = Rig::new("in-flight");
    rig.start();
    rig.advance(100);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 0);

    rig.svc.shutdown(&mut rig.bus, &mut rig.link);
    rig.link.clear();
    rig.advance(200);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 0);
}

// ------------------------------------------------------- reinit invalidation

#[test]
fn reinit_clears_the_pending_rtc_request() {
    let mut rig = Rig::new("reinit");
    rig.start();
    rig.segment();
    rig.advance(10);
    let stale = rig.rtc_token();
    rig.link.clear();

    // A reset info makes the service re-run the init sequence.
    let payload = cbor::encode(
        T_BLE_DEBUG,
        S_DEBUG_RESET_INFO - T_BLE_DEBUG,
        &Value::Array(vec![Value::U64(1), Value::U64(1)]),
    );
    rig.svc
        .handle_frame(T_BLE_DEBUG as u8, &payload, &mut rig.bus, &mut rig.link)
        .unwrap();

    // A reply to the pre-init request must not move the clock.
    rig.rtc_reply(stale, TEST_NOW + 60);
    assert!(rig.clock_calls().is_empty(), "stale reply after re-init");

    // The completion of the post-init negotiation requests a fresh token.
    rig.advance(20);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_GET), 1);
    let fresh = rig.rtc_token();
    rig.rtc_reply(fresh, TEST_NOW + 60);
    assert_eq!(rig.clock_calls(), vec![TEST_NOW + 60]);
}

// ------------------------------------------------------- trusted-time monitor

#[test]
fn monitor_waits_five_seconds_then_seeds_from_a_changed_gps_clock() {
    let mut rig = Rig::new("monitor");
    // start() ends after the paced init sequence: 300 ms.
    rig.start();
    let first_poll = 300 + TRUSTED_TIME_INITIAL_DELAY_MS;
    rig.set_clock("gps", "1750000000");

    rig.advance(first_poll - 1);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 0);
    rig.advance(first_poll);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);

    // The same `synced-at` on the next tick and the next poll does not re-seed.
    rig.advance(first_poll + 1);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
    rig.advance(first_poll + TRUSTED_TIME_POLL_MS);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);

    // A changed `synced-at` seeds on the next 5-minute poll.
    rig.set_clock("gps", "1750000300");
    rig.advance(first_poll + 2 * TRUSTED_TIME_POLL_MS - 1);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
    rig.advance(first_poll + 2 * TRUSTED_TIME_POLL_MS);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 2);
}

#[test]
fn a_modem_style_clock_write_seeds_the_retained_clock() {
    let mut rig = Rig::new("modem-clock");
    rig.start();
    let first_poll = 300 + TRUSTED_TIME_INITIAL_DELAY_MS;

    // The exact hash modem-service writes after an accepted GPS `settime`.
    rig.bus
        .state_push(
            StateKey::Clock,
            &[
                ("source".to_string(), Val::Text("gps".into())),
                (
                    "synced-at".to_string(),
                    Val::Text("2026-04-10T12:00:00Z".into()),
                ),
                (
                    "updated".to_string(),
                    Val::Text("2026-04-10T12:00:02Z".into()),
                ),
            ],
        )
        .expect("write clock");

    rig.advance(first_poll);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
}

#[test]
fn monitor_ignores_a_non_gps_clock_source() {
    let mut rig = Rig::new("monitor-ntp-source");
    rig.start();
    let first_poll = 300 + TRUSTED_TIME_INITIAL_DELAY_MS;

    // No `clock` hash at all is not a confirmation.
    rig.advance(first_poll);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 0);

    // `clock.source` must be exactly `gps`; another source never seeds, even
    // when its `synced-at` changes between polls.
    rig.set_clock("ntp", "1750000000");
    rig.advance(first_poll + TRUSTED_TIME_POLL_MS);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 0);
    rig.set_clock("ntp", "1750000300");
    rig.advance(first_poll + 2 * TRUSTED_TIME_POLL_MS);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 0);

    // Once the source says `gps` with a stamp, the monitor seeds.
    rig.set_clock("gps", "1750000600");
    rig.advance(first_poll + 3 * TRUSTED_TIME_POLL_MS);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
}

#[test]
fn ntp_tracking_parser_matches_chrony_rules() {
    let (ref_id, leap) =
        parse_ntp_tracking("Reference ID    : C0A80101 (ntp.example)\nLeap status     : Normal\n");
    assert_eq!(ref_id, "C0A80101");
    assert_eq!(leap, "Normal");
    assert!(!pseudo_ntp_reference(&ref_id));

    assert!(pseudo_ntp_reference(""));
    assert!(pseudo_ntp_reference("7F7F0102"));
    assert!(pseudo_ntp_reference("127.0.0.1"));
    assert!(!pseudo_ntp_reference("192.168.1.1"));
}

// ------------------------------------------------------- inbound system time

#[test]
fn system_time_frame_sets_the_clock_and_seeds_the_retained_clock() {
    let mut rig = Rig::new("system-time");
    let stamp = TEST_NOW + 3_600;

    let payload = cbor::encode(
        T_SCOOTER_INFO,
        S_INFO_SYSTEM_TIME,
        &Value::Text(stamp.to_string()),
    );
    rig.svc
        .handle_frame(T_SCOOTER_INFO as u8, &payload, &mut rig.bus, &mut rig.link)
        .unwrap();
    assert_eq!(rig.clock_calls(), vec![stamp]);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);

    // A non-string value is ignored.
    let payload = cbor::encode(T_SCOOTER_INFO, S_INFO_SYSTEM_TIME, &Value::U64(1));
    rig.svc
        .handle_frame(T_SCOOTER_INFO as u8, &payload, &mut rig.bus, &mut rig.link)
        .unwrap();
    assert_eq!(rig.clock_calls(), vec![stamp]);

    // An unparseable string is logged and ignored.
    let payload = cbor::encode(
        T_SCOOTER_INFO,
        S_INFO_SYSTEM_TIME,
        &Value::Text("not-a-time".into()),
    );
    rig.svc
        .handle_frame(T_SCOOTER_INFO as u8, &payload, &mut rig.bus, &mut rig.link)
        .unwrap();
    assert_eq!(rig.clock_calls(), vec![stamp]);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
}

#[test]
fn ble_time_and_nrf_rtc_restore_publish_clock_and_persist_hwclock_stamp() {
    let mut rig = Rig::new("hwclock-and-bus");
    let stamp_path = rig._dir.0.join("hwclock");
    rig.svc.set_hwclock_stamp(&stamp_path);

    // 1. BLE system time sets Linux clock, seeds nRF, writes StateKey::Clock(source=ble),
    //    and advances the on-disk hwclock stamp.
    let ble_epoch = TEST_NOW + 3_600;
    let payload = cbor::encode(
        T_SCOOTER_INFO,
        S_INFO_SYSTEM_TIME,
        &Value::Text(ble_epoch.to_string()),
    );
    rig.svc
        .handle_frame(T_SCOOTER_INFO as u8, &payload, &mut rig.bus, &mut rig.link)
        .unwrap();
    let clock = rig.bus.state_get(StateKey::Clock).expect("clock state");
    assert_eq!(
        clock.get("source").map(|v| v.to_string()).as_deref(),
        Some("ble")
    );
    assert!(clock
        .get("synced-at")
        .map(|v| !v.to_string().is_empty())
        .unwrap_or(false));
    assert_eq!(
        std::fs::read_to_string(&stamp_path).unwrap().trim(),
        ble_epoch.to_string()
    );

    // 2. An older nRF RTC restore does not rewind the on-disk hwclock stamp,
    //    whereas a newer nRF RTC restore advances it and publishes source=nrf-rtc.
    rig.start();
    rig.segment();
    rig.advance(10);
    let token = rig.rtc_token();
    let newer_rtc = ble_epoch + 600;
    rig.rtc_reply(token, newer_rtc);
    assert_eq!(rig.clock_calls(), vec![ble_epoch, newer_rtc]);
    let clock = rig.bus.state_get(StateKey::Clock).expect("clock state");
    assert_eq!(
        clock.get("source").map(|v| v.to_string()).as_deref(),
        Some("nrf-rtc")
    );
    assert_eq!(
        std::fs::read_to_string(&stamp_path).unwrap().trim(),
        newer_rtc.to_string()
    );
}

#[test]
fn ntp_periodically_reseeds_nrf_rtc_to_cancel_crystal_drift() {
    let mut rig = Rig::new("ntp-reseed");
    let stamp_path = rig._dir.0.join("hwclock");
    rig.svc.set_hwclock_stamp(&stamp_path);
    // Do not arm the real `chronyc` monitor (`rig.start()`); drive `now_ms`
    // directly via `advance()` and feed scripted `ntp_trusted` samples.
    rig.advance(1_000);

    // First trusted NTP sample seeds immediately.
    rig.svc.sync_trusted_time(None, true, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);
    assert_eq!(
        std::fs::read_to_string(&stamp_path).unwrap().trim(),
        TEST_NOW.to_string()
    );

    // Before TRUSTED_TIME_RESEED_MS elapses, ongoing NTP trust does not spam RTC_SET.
    rig.advance(1_000 + TRUSTED_TIME_RESEED_MS - 1);
    rig.svc.sync_trusted_time(None, true, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 1);

    // Once TRUSTED_TIME_RESEED_MS has elapsed, NTP refreshes the nRF retained clock.
    rig.advance(1_000 + TRUSTED_TIME_RESEED_MS);
    rig.svc.sync_trusted_time(None, true, &mut rig.link);
    assert_eq!(rig.link.count(T_RTC, T_RTC + S_RTC_SET), 2);
}
