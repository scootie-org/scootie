//! A keepalive PING whose write fails is a miss, not a silent retry.
//!
//! When a PING write fails, the keepalive counts it as a miss and falls back
//! to the boot baud rate at the miss limit, while propagating the write error
//! to the service so it lands on the `ble`/1 serial fault surface instead of
//! being dropped.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, LinkManager, NrfLink};
use scootie_bluetooth::usock::Decoder;
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;

// ------------------------------------------------------------------ test bus

struct TestBus {
    dir: PathBuf,
    broker: Arc<Broker>,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-keepalive-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&dir.join("bus.sock")).unwrap();
        let serving = broker.clone();
        std::thread::spawn(move || {
            let _ = broker::serve(serving, listener);
        });
        let client = Client::connect(&dir.join("bus.sock")).unwrap();
        TestBus { dir, broker, client }
    }

    /// The active members of the `ble` fault set (`ble:fault`).
    fn ble_faults(&mut self) -> Vec<String> {
        self.client.set_all("ble:fault").unwrap()
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        // `Broker` has no shutdown; the socket is unlinked with the temp dir.
        let _ = &self.broker;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------ wire double

/// Reads work, writes stop working on demand: the nRF is alive enough to keep
/// the port open, but every frame the host sends disappears into a dead shifter.
struct KeepaliveLink {
    written: Vec<(u16, u16, Value)>,
    reopens: Vec<u32>,
    writes_fail: bool,
}

impl KeepaliveLink {
    fn new() -> KeepaliveLink {
        KeepaliveLink {
            written: Vec::new(),
            reopens: Vec::new(),
            writes_fail: false,
        }
    }

    fn pings(&self) -> Vec<(u16, u16, Value)> {
        self.written
            .iter()
            .filter(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_PING)
            .cloned()
            .collect()
    }
}

fn decode_one(bytes: &[u8]) -> (u16, u16, Value) {
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    (e.msg_type, e.subtype, e.value.clone())
}

impl NrfLink for KeepaliveLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        if self.writes_fail {
            return Err(LinkError("injected keepalive write failure".to_string()));
        }
        let (ty, sub, value) = decode_one(bytes);
        self.written.push((ty, sub, value));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

// ------------------------------------------------------------------ tests

/// Drive CAPS → BAUD_SET → reopen → PING to the verified 1 Mbaud keepalive.
fn negotiate(link: &mut KeepaliveLink, lm: &mut LinkManager, now: u64) {
    let caps_abs = T_LINK + S_LINK_CAPS;
    lm.start_negotiation(now, link);
    lm.on_link_message(
        now + 10,
        caps_abs,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
        link,
    );
    lm.on_link_message(
        now + 20,
        T_LINK + S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
        link,
    );
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_FAST));
    let nonce = link
        .pings()
        .pop()
        .expect("PING verify")
        .2
        .as_u64()
        .unwrap() as u32;
    lm.on_link_message(
        now + 30,
        T_LINK + S_LINK_PING,
        &Value::U64(nonce as u64),
        link,
    );
}

/// A failed keepalive write is one miss, and the miss limit falls back to the
/// boot baud rate and asks the service to re-initialise. Against the old
/// `send(...).is_ok()` the keepalive stayed at 1 Mbaud forever.
#[test]
fn failed_keepalive_write_counts_misses_and_falls_back_at_the_limit() {
    let mut link = KeepaliveLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    link.writes_fail = true;
    let t = 30 + KEEPALIVE_PERIOD_MS;
    lm.tick(t, &mut link, Default::default());
    assert_eq!(
        lm.current_baud(),
        LINK_BAUD_FAST,
        "one failed PING write is one miss, not a fallback"
    );
    assert!(!lm.take_needs_reinit());

    lm.tick(t + KEEPALIVE_PERIOD_MS, &mut link, Default::default());
    assert_eq!(
        lm.current_baud(),
        LINK_BAUD_DEFAULT,
        "the second failed write must reach the miss limit and fall back"
    );
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_DEFAULT));
    assert!(
        lm.take_needs_reinit(),
        "a fallback must re-initialise the nRF"
    );
}

/// The write error must reach the service and raise `ble`/1; recording no miss
/// also meant no fallback, so both assertions fail on the old code.
#[test]
fn failed_keepalive_write_raises_the_serial_fault() {
    let mut bus = TestBus::new("write-fault");
    let mut service = Service::new(Config::default());
    let mut link = KeepaliveLink::new();
    service
        .start(0, &mut bus.client, &mut link)
        .expect("a writable link starts");

    {
        let lm = service.link_manager_mut();
        lm.on_link_message(
            10,
            T_LINK + S_LINK_CAPS,
            &Value::U64(LINK_CAP_BAUD_1M as u64),
            &mut link,
        );
        lm.on_link_message(
            20,
            T_LINK + S_LINK_BAUD_SET,
            &Value::U64(LINK_BAUD_FAST as u64),
            &mut link,
        );
    }
    let nonce = link
        .pings()
        .pop()
        .expect("PING verify")
        .2
        .as_u64()
        .unwrap() as u32;
    service.link_manager_mut().on_link_message(
        30,
        T_LINK + S_LINK_PING,
        &Value::U64(nonce as u64),
        &mut link,
    );
    assert_eq!(
        service.link_manager_mut().current_baud(),
        LINK_BAUD_FAST
    );

    link.writes_fail = true;
    let t = 30 + KEEPALIVE_PERIOD_MS;
    service.advance_to(t, &mut bus.client, &mut link);
    assert!(
        bus.ble_faults().contains(&"1".to_string()),
        "the failed PING write must raise ble/1, got {:?}",
        bus.ble_faults()
    );

    service.advance_to(t + KEEPALIVE_PERIOD_MS, &mut bus.client, &mut link);
    assert_eq!(
        service.link_manager_mut().current_baud(),
        LINK_BAUD_DEFAULT,
        "the link must be back at the boot baud rate"
    );
}
