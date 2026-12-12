//! An init write failure raises `ble`/2 and the service stays up.
//!
//! The service runs against a real in-process broker; only the wire is a
//! double, so the fault truly lands on the bus surface.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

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
            "scootie-bt-init-faults-{tag}-{}-{}",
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
        TestBus {
            dir,
            broker,
            client,
        }
    }

    /// The active members of the `ble` fault set (`ble:fault`).
    fn ble_faults(&mut self) -> Vec<String> {
        self.client.set_all("ble:fault").unwrap()
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = &self.broker;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A client whose peer accepted and immediately hung up: every call fails.
fn dead_bus_client(dir: &Path) -> Client {
    let path = dir.join("dead.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let peer = std::thread::spawn(move || {
        let _ = listener.accept();
    });
    let client = Client::connect(&path).unwrap();
    peer.join().unwrap();
    client
}

// ------------------------------------------------------------------ wire doubles

/// Records every frame; fails the n-th write (1-based) when asked, or every
/// write from the n-th attempt onward.
#[derive(Default)]
struct FakeLink {
    fail_write: Option<usize>,
    fail_from: Option<usize>,
    attempts: usize,
    writes: Vec<Vec<u8>>,
}

impl NrfLink for FakeLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.attempts += 1;
        if self.fail_write == Some(self.attempts) {
            return Err(LinkError("injected init write failure".to_string()));
        }
        if self.fail_from.is_some_and(|n| self.attempts >= n) {
            return Err(LinkError("injected link write failure".to_string()));
        }
        self.writes.push(bytes.to_vec());
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
}

impl FakeLink {
    fn ids(&self) -> Vec<u8> {
        self.writes.iter().map(|w| w[2]).collect()
    }
}

/// A port that cannot be opened at all.
struct ClosedLink;

impl NrfLink for ClosedLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Err(LinkError("cannot open /dev/ttymxc1".to_string()))
    }
    fn close(&mut self) {}
    fn write(&mut self, _bytes: &[u8]) -> Result<(), LinkError> {
        unreachable!("a link that failed to open is never written")
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
}

// ------------------------------------------------------------------ tests

/// Frame 4 fails; frames 5-7 still go out, `start` still succeeds, and the
/// first failure is surfaced as `ble`/2 instead of exiting the process.
#[test]
fn init_write_failure_raises_ble_nrf_init_fault_and_keeps_running() {
    let mut bus = TestBus::new("write-failure");
    // Frame 3 carries this version; without it the sequence has six frames.
    bus.client
        .state_push(
            StateKey::VersionMdb,
            &[("version_id".to_string(), Val::Text("1.2.3".to_string()))],
        )
        .unwrap();
    let mut service = Service::new(Config::default());
    let mut link = FakeLink {
        fail_write: Some(4),
        ..Default::default()
    };

    service
        .start(0, &mut bus.client, &mut link)
        .expect("an init write failure must not fail start");
    assert_eq!(
        bus.ble_faults(),
        vec!["2".to_string()],
        "an init write failure must raise ble/2"
    );
    assert_eq!(
        service.init_fault(),
        Some("injected init write failure"),
        "the fault must carry the first frame failure"
    );

    let ids = link.ids();
    assert!(
        ids.len() >= 6,
        "frame 4 failed but frames 5-7 must still be attempted: {ids:?}"
    );
    assert_eq!(ids[0], T_DATA_STREAM as u8);
    assert_eq!(ids[1], T_BLE_VERSION as u8);
    assert_eq!(ids[2], T_SCOOTER_INFO as u8);
    // Frame 4 failed, so it is absent; 5-7 must still be on the wire.
    assert_eq!(
        &ids[3..6],
        &[
            T_DATA_STREAM as u8,
            T_DATA_STREAM as u8,
            T_BLE_COMMAND as u8
        ],
        "frames 5-7 must still be attempted after frame 4 failed"
    );
}

/// A later clean sequence clears the fault.
#[test]
fn subsequent_successful_init_clears_the_fault() {
    let mut bus = TestBus::new("clear");
    let mut service = Service::new(Config::default());
    let mut bad = FakeLink {
        fail_write: Some(4),
        ..Default::default()
    };
    service
        .start(0, &mut bus.client, &mut bad)
        .expect("a failed init is degraded, not fatal");
    assert_eq!(bus.ble_faults(), vec!["2".to_string()]);

    let mut good = FakeLink::default();
    service
        .start(0, &mut bus.client, &mut good)
        .expect("the re-init still runs");
    assert!(
        bus.ble_faults().is_empty(),
        "a successful init sequence must clear ble/2"
    );
}

/// Cached `vehicle.state` and a link that fails only the post-init push (write
/// 8): the push must not exit the process. `start` returns Ok and the failure
/// reaches the existing `ble`/1 serial surface. The field stays unsent, so the
/// next tick after the link recovers pushes it — and because the init sequence
/// itself succeeded, that retry cannot come from a re-init clearing the cache.
#[test]
fn cached_state_write_failure_is_not_fatal_and_raises_ble_serial_fault() {
    let mut bus = TestBus::new("forward-failure");
    // A seeded version keeps the init on the canonical seven-frame path, so no
    // CAPS fallback fires and no re-init masks a wrongly cached value.
    bus.client
        .state_push(
            StateKey::VersionMdb,
            &[("version_id".to_string(), Val::Text("1.2.3".to_string()))],
        )
        .unwrap();
    bus.client
        .state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text("parked".to_string()))],
        )
        .unwrap();
    let mut service = Service::new(Config::default());
    // Writes 1-7 are the init frames; write 8 is the post-init state push.
    let mut link = FakeLink {
        fail_write: Some(8),
        ..Default::default()
    };

    service
        .start(0, &mut bus.client, &mut link)
        .expect("a link write failure outside the init sequence must not fail start");
    assert!(
        service.init_fault().is_none(),
        "the seven-frame init sequence itself succeeded"
    );
    assert_eq!(
        &link.ids()[..7],
        &[
            T_DATA_STREAM as u8,
            T_BLE_VERSION as u8,
            T_SCOOTER_INFO as u8,
            T_BLE_PARAM as u8,
            T_DATA_STREAM as u8,
            T_DATA_STREAM as u8,
            T_BLE_COMMAND as u8
        ],
        "the init sequence must complete before the push fails"
    );
    assert_eq!(
        bus.ble_faults(),
        vec!["1".to_string()],
        "a forwarding write failure is a serial fault (ble/1)"
    );

    // The link recovers; the failed push must be retried because it was never
    // marked seen, not because a re-init cleared the cache.
    let before = link.writes.len();
    link.fail_write = None;
    service.advance_to(20, &mut bus.client, &mut link);
    let retried = &link.ids()[before..];
    assert!(
        retried.contains(&(T_VEHICLE_STATE as u8)),
        "the state whose write failed must be retried: {retried:?}"
    );
    for init_only in [T_BLE_VERSION, T_SCOOTER_INFO, T_BLE_PARAM, T_BLE_COMMAND] {
        assert!(
            !retried.contains(&(init_only as u8)),
            "the retry must not be a full re-init: {retried:?}"
        );
    }
    assert!(bus.ble_faults().is_empty(), "a recovered link clears ble/1");
}

/// On the canonical 7-frame path the init sequence succeeds, so only the
/// forwarding failure is surfaced — as `ble`/1, never `ble`/2.
#[test]
fn post_init_forward_failure_raises_only_the_serial_fault() {
    let mut bus = TestBus::new("forward-after-init");
    bus.client
        .state_push(
            StateKey::VersionMdb,
            &[("version_id".to_string(), Val::Text("1.2.3".to_string()))],
        )
        .unwrap();
    bus.client
        .state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text("parked".to_string()))],
        )
        .unwrap();
    let mut service = Service::new(Config::default());
    // Seven init frames go out; the eighth write (the state push) fails.
    let mut link = FakeLink {
        fail_from: Some(8),
        ..Default::default()
    };

    service
        .start(0, &mut bus.client, &mut link)
        .expect("a post-init write failure must not fail start");
    assert!(
        service.init_fault().is_none(),
        "the 7-frame init sequence itself succeeded"
    );
    assert_eq!(
        link.ids(),
        vec![
            T_DATA_STREAM as u8,
            T_BLE_VERSION as u8,
            T_SCOOTER_INFO as u8,
            T_BLE_PARAM as u8,
            T_DATA_STREAM as u8,
            T_DATA_STREAM as u8,
            T_BLE_COMMAND as u8
        ],
        "the 7-frame init sequence must still go out"
    );
    assert_eq!(
        bus.ble_faults(),
        vec!["1".to_string()],
        "a forwarding failure is ble/1 (serial), not ble/2 (init)"
    );
}

/// Only bus/link open errors remain fatal.
#[test]
fn start_still_fails_on_bus_or_link_open_errors() {
    let bus = TestBus::new("open-errors");
    let mut service = Service::new(Config::default());
    let mut link = FakeLink::default();
    let mut dead = dead_bus_client(&bus.dir);
    let err = service
        .start(0, &mut dead, &mut link)
        .expect_err("an unreachable datastore is fatal");
    assert!(
        err.to_string().contains("datastore"),
        "unexpected error: {err}"
    );
    assert!(link.writes.is_empty(), "the UART must stay shut");

    let mut bus = TestBus::new("link-open");
    let mut service = Service::new(Config::default());
    let err = service
        .start(0, &mut bus.client, &mut ClosedLink)
        .expect_err("an unopenable UART is fatal");
    assert!(
        err.to_string().contains("opening"),
        "unexpected error: {err}"
    );
}
