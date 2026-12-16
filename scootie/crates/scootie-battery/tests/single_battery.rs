//! Single-battery configuration: CLI role flags, the dual-battery setting's
//! effect on the configured role, and the refusal to run with no active slot.
//!
//! The system under test is the shipped `Service` over a real in-process
//! broker; only the PN7150 is scripted. Time is the virtual clock.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scootie_battery::config::{Role, ServiceConfig};
use scootie_battery::device::{NfcDevice, NfcError, Tag};
use scootie_battery::{Reader, Service};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

/// Unique per call as well as per process: the test harness runs these
/// concurrently and a coarse clock can repeat `as_nanos()`.
static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Bus {
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `seeded=false` models a cold bus before the settings defaults are hydrated,
/// which is the only way the key can be absent.
fn start_bus(seeded: bool) -> Bus {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scootie-battery-single-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    if seeded {
        broker.seed_settings().unwrap();
    }
    let listener = broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });
    Bus { dir, socket }
}

impl Bus {
    fn connect(&self) -> Client {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match Client::connect(&self.socket) {
                Ok(mut c) => {
                    c.set_io_timeout(Duration::from_secs(5));
                    return c;
                }
                Err(e) => {
                    assert!(std::time::Instant::now() < deadline, "connect: {e}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

/// Scripted reader set: no tags, only device-index bookkeeping.
#[derive(Default)]
struct Dev {
    devs_touched: Vec<usize>,
}

impl NfcDevice for Dev {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.devs_touched.push(dev);
        Ok(())
    }
    fn deinitialize(&mut self, _dev: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn start_discovery(&mut self, dev: usize, _period_ms: u32) -> Result<(), NfcError> {
        self.devs_touched.push(dev);
        Ok(())
    }
    fn stop_discovery(&mut self, _dev: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn select_tag(&mut self, _dev: usize, _index: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError> {
        self.devs_touched.push(dev);
        Ok(Vec::new())
    }
    fn wait_event(&mut self, _dev: usize, _timeout_ms: u32) -> Result<bool, NfcError> {
        Ok(true)
    }
    fn read_binary(&mut self, _dev: usize, _address: u16) -> Result<Vec<u8>, NfcError> {
        Ok(Vec::new())
    }
    fn write_binary(&mut self, _dev: usize, _address: u16, _data: &[u8]) -> Result<(), NfcError> {
        Ok(())
    }
}

struct Rig {
    _bus: Bus,
    client: Client,
    busconn: Client,
    svc: Service,
    dev: Dev,
    now: u64,
}

fn rig(readers: Vec<Reader>) -> Rig {
    rig_with_bus(readers, true)
}

fn rig_with_bus(readers: Vec<Reader>, seeded: bool) -> Rig {
    let bus = start_bus(seeded);
    let client = bus.connect();
    let busconn = bus.connect();
    let svc = Service::with_readers(ServiceConfig::default(), readers);
    Rig {
        _bus: bus,
        client,
        busconn,
        svc,
        dev: Dev::default(),
        now: 0,
    }
}

impl Rig {
    fn set_dual_battery(&mut self, value: Val) {
        self.client
            .state_push(
                StateKey::Settings,
                &[("scooter.dual-battery".into(), value)],
            )
            .unwrap();
    }

    fn start(&mut self) {
        self.svc.start(&mut self.busconn, &mut self.dev);
    }

    fn advance(&mut self, ms: u64) {
        self.now += ms;
        self.svc
            .advance_to(self.now, &mut self.busconn, &mut self.dev);
    }

    fn pump(&mut self) {
        self.svc.pump(&mut self.busconn, &mut self.dev);
    }

    fn field(&mut self, key: StateKey, field: &str) -> Option<String> {
        self.client.state_get(key).ok().and_then(|h| {
            h.get(field).map(|v| match v {
                Val::Text(t) => t.clone(),
                Val::Int(i) => i.to_string(),
                Val::Bool(b) => b.to_string(),
                _ => String::new(),
            })
        })
    }
}

fn active_reader() -> Vec<Reader> {
    vec![
        Reader::new(0, Role::Active, true, 0),
        Reader::new(1, Role::Active, true, 0),
    ]
}

fn push_battery(r: &mut Rig, key: StateKey, mv: u64) {
    r.client
        .state_push(key, &[("voltage".to_string(), Val::Text(mv.to_string()))])
        .unwrap();
}

/// An absent key leaves the role the operator configured (here
/// `--battery1-active`) untouched through startup.
#[test]
fn absent_dual_battery_setting_keeps_the_configured_role() {
    let mut r = rig_with_bus(active_reader(), false);
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Active);
    assert!(r.svc.reader(1).enabled);
}

/// `scooter.dual-battery=false` makes slot 1 inactive and disabled.
#[test]
fn dual_battery_false_disables_the_configured_active_slot() {
    let mut r = rig(active_reader());
    r.set_dual_battery(Val::Text("false".into()));
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Inactive);
    assert!(!r.svc.reader(1).enabled);
}

/// `scooter.dual-battery=true` activates a slot configured inactive.
#[test]
fn dual_battery_true_activates_a_configured_inactive_slot() {
    let mut r = rig(vec![
        Reader::new(0, Role::Active, true, 0),
        Reader::new(1, Role::Inactive, false, 0),
    ]);
    r.set_dual_battery(Val::Text("true".into()));
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Active);
    assert!(r.svc.reader(1).enabled);
}

/// Cached bus voltage is not admission evidence and must not evict an already
/// supplying pack. Role preference is retained; the raw-NFC coordinator gates ON.
#[test]
fn cached_voltage_cannot_override_startup_role() {
    let mut r = rig(active_reader());
    push_battery(&mut r, StateKey::Battery0, 50_000);
    push_battery(&mut r, StateKey::Battery1, 52_000);
    r.set_dual_battery(Val::Text("true".into()));
    r.start();
    assert_eq!(
        r.svc.reader(1).role,
        Role::Active,
        "a cached voltage cannot turn off an established supply"
    );
    assert!(r.svc.reader(1).enabled);
}

/// A delta within the cap (here exactly `scooter.max-voltage-delta`) activates
/// a slot configured inactive at startup.
#[test]
fn startup_dual_battery_activates_within_the_delta_cap() {
    let mut r = rig(vec![
        Reader::new(0, Role::Active, true, 0),
        Reader::new(1, Role::Inactive, false, 0),
    ]);
    push_battery(&mut r, StateKey::Battery0, 50_000);
    push_battery(&mut r, StateKey::Battery1, 51_000);
    r.set_dual_battery(Val::Text("true".into()));
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Active);
    assert!(r.svc.reader(1).enabled);
}

/// A configuration-disabled slot is not in the reader set: nothing publishes
/// `battery:1`, the device is never touched, and a later dual-battery change
/// does not resurrect it.
#[test]
fn single_reader_service_never_touches_slot_one() {
    let mut r = rig(vec![Reader::new(0, Role::Active, true, 0)]);
    r.start();
    r.advance(1_000);
    r.pump();

    assert_eq!(r.svc.readers.len(), 1);
    assert!(
        r.field(StateKey::Battery1, "present").is_none(),
        "a disabled slot must not publish battery:1"
    );
    assert!(
        !r.dev.devs_touched.contains(&1),
        "a disabled slot must not touch NFC device 1"
    );

    r.set_dual_battery(Val::Text("true".into()));
    r.pump();
    r.advance(1_000);
    assert_eq!(
        r.svc.readers.len(),
        1,
        "a dual-battery change must not create a reader"
    );
    assert!(
        r.field(StateKey::Battery1, "present").is_none(),
        "a dual-battery change must not publish a disabled slot"
    );
    assert!(!r.dev.devs_touched.contains(&1));
}

/// Startup is refused when no configured reader has the active role.
#[test]
fn no_active_reader_is_refused_at_startup() {
    let svc = Service::with_readers(
        ServiceConfig::default(),
        vec![Reader::new(0, Role::Inactive, false, 0)],
    );
    let err = svc
        .validate()
        .expect_err("a service with no active reader must be rejected");
    assert!(
        err.contains("active"),
        "the error should name the missing active reader: {err}"
    );
    assert!(Service::with_readers(
        ServiceConfig::default(),
        vec![Reader::new(0, Role::Active, true, 0)]
    )
    .validate()
    .is_ok());
}
