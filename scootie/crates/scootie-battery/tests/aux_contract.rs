//! The aux/cb battery wire contract at the bus boundary.
//!
//! `aux-battery` and `cb-battery` are owned by `bluetooth-service`: the
//! battery service only *consumes* `aux-battery.voltage` for the aux-low
//! keep-active override. These tests pin the shape it accepts on the wire and
//! guard that the service never becomes a producer of either key.
//!
//! The system under test is the shipped `scootie_battery::Service`; the bus is a
//! real in-process `scootie_bus::broker::Broker`, only the PN7150 is scripted.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scootie_battery::config::{Role, ServiceConfig};
use scootie_battery::device::{NfcDevice, NfcError, Tag};
use scootie_battery::reader::St;
use scootie_battery::{Reader, Service};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

/// Unique per call as well as per process: the test harness runs these
/// concurrently and a coarse clock can repeat `as_nanos()`.
static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// ------------------------------------------------------------------ the bus

struct Bus {
    dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A real broker in this process, seeded and bound exactly like `scootie-broker`.
fn start_bus() -> Bus {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scootie-battery-aux-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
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

// ------------------------------------------------------------- scripted NFC

const S_ACTIVE: u32 = 0xC658_3518;
const CMD_ON: &str = "cmd:50505050";

fn blocks(voltage: u16, current: i16, charge: u8, state: u32) -> [Vec<u8>; 3] {
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&current.to_le_bytes());
    s0.push(1);
    s0.push(0);
    s0.extend_from_slice(&(charge as u16).to_le_bytes());
    s0.extend_from_slice(&100u16.to_le_bytes());
    s0.extend_from_slice(&0u16.to_le_bytes());
    s0.extend_from_slice(&[25u8, 25, 99, 0]);

    let mut s1 = Vec::with_capacity(16);
    s1.extend_from_slice(&state.to_le_bytes());
    s1.extend_from_slice(b"UNU-TEST-0001");

    let mut s2 = Vec::with_capacity(16);
    s2.extend_from_slice(b"ABCD");
    s2.extend_from_slice(b"20240115");
    s2.extend_from_slice(&7u16.to_le_bytes());
    s2.push(24);
    s2.push(24);

    [s0, s1, s2]
}

fn frame(voltage: u16, charge: u8, state: u32) -> [Vec<u8>; 3] {
    blocks(voltage, -40, charge, state)
}

#[derive(Default)]
struct Dev {
    log: Vec<String>,
    present: bool,
    blocks: [Vec<u8>; 3],
}

impl Dev {
    fn inject(&mut self, f: &[Vec<u8>; 3], present: bool) {
        self.blocks = [f[0].clone(), f[1].clone(), f[2].clone()];
        self.present = present;
    }

    fn count(&self, line: &str) -> usize {
        self.log.iter().filter(|l| *l == line).count()
    }
}

impl NfcDevice for Dev {
    fn initialize(&mut self, _dev: usize) -> Result<(), NfcError> {
        self.log.push("init".into());
        Ok(())
    }
    fn deinitialize(&mut self, _dev: usize) -> Result<(), NfcError> {
        self.log.push("deinit".into());
        Ok(())
    }
    fn start_discovery(&mut self, _dev: usize, period_ms: u32) -> Result<(), NfcError> {
        self.log.push(format!("disc:{period_ms}"));
        Ok(())
    }
    fn stop_discovery(&mut self, _dev: usize) -> Result<(), NfcError> {
        self.log.push("stopdisc".into());
        Ok(())
    }
    fn select_tag(&mut self, _dev: usize, _index: u32) -> Result<(), NfcError> {
        self.log.push("select".into());
        Ok(())
    }
    fn detect_tags(&mut self, _dev: usize) -> Result<Vec<Tag>, NfcError> {
        self.log.push("detect".into());
        if self.present {
            Ok(vec![Tag {
                uid: vec![0x04, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01],
                t2t: true,
            }])
        } else {
            Ok(vec![])
        }
    }
    fn wait_event(&mut self, _dev: usize, _timeout_ms: u32) -> Result<bool, NfcError> {
        // A scripted controller always has its verdict pending.
        Ok(true)
    }
    fn read_binary(&mut self, _dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        self.log.push(format!("rd:{address:04x}"));
        Ok(match address {
            0x0300 => self.blocks[0].clone(),
            0x0310 => self.blocks[1].clone(),
            0x0320 => self.blocks[2].clone(),
            _ => Vec::new(),
        })
    }
    fn write_binary(&mut self, _dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError> {
        if address == 0x0330 && data.len() == 4 {
            let word = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            self.log.push(format!("cmd:{word:08x}"));
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ driving

struct Rig {
    _bus: Bus,
    /// Assertion/injection connection.
    client: Client,
    /// Connection the service drives.
    busconn: Client,
    svc: Service,
    dev: Dev,
    now: u64,
}

fn rig() -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    let svc = Service::with_readers(
        ServiceConfig {
            heartbeat_timeout_ms: 1_000,
            update_on_ms: 1_000,
            off_update_time_ms: 1_800_000,
        },
        vec![Reader::new(0, Role::Active, true, 0)],
    );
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
    fn push_vehicle(&mut self, state: &str, seatbox: &str) {
        self.client
            .state_push(
                StateKey::Vehicle,
                &[
                    ("state".to_string(), Val::Text(state.to_string())),
                    ("seatbox:lock".to_string(), Val::Text(seatbox.to_string())),
                ],
            )
            .unwrap();
    }

    fn push_val(&mut self, key: StateKey, field: &str, value: Val) {
        self.client
            .state_push(key, &[(field.to_string(), value)])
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

    fn hash(&mut self, key: StateKey) -> Vec<String> {
        self.client
            .state_get(key)
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }
}

/// Start with no pack and settle the reader in `TagAbsent`, where a restart
/// request observably re-enters discovery.
fn settled_rig() -> Rig {
    let mut r = rig();
    r.start();
    r.advance(12_000);
    assert_eq!(
        r.svc.reader(0).state(),
        St::TagAbsent,
        "precondition: reader not settled (log={:?})",
        &r.dev.log[r.dev.log.len().saturating_sub(8)..]
    );
    r
}

// ------------------------------------------------------------------- tests

/// Low aux voltage latches keep-active. There is no public latch accessor, so
/// the observable is the consequence `handle_seatbox_lock_change` draws from
/// `effective_keep_active()`: a seatbox open disables an active reader unless
/// the latch (or the user setting) keeps it enabled.
fn assert_latches(reading: Val, label: &str) {
    let mut r = settled_rig();
    r.push_val(StateKey::AuxBattery, "voltage", reading);
    r.pump();
    r.push_vehicle("stand-by", "open");
    r.pump();
    assert!(
        r.svc.reader(0).enabled,
        "{label}: numeric aux voltage did not drive the aux-low latch"
    );
}

/// The wire shape: a numeric voltage arrives as text or as an integer; both
/// must evaluate the aux-low latch.
#[test]
fn numeric_aux_voltage_as_text_and_int_both_engage_the_latch() {
    assert_latches(Val::Text("11000".into()), "Val::Text");
    assert_latches(Val::Int(11_000), "Val::Int");
}

/// Malformed text and an absent value are ignored: no latch, no panic. A later
/// valid reading still works (a bogus value does not poison the path).
#[test]
fn malformed_and_absent_aux_voltage_are_ignored() {
    let mut r = settled_rig();

    // Absent: nothing pushed, so the open must disable the reader.
    r.pump();
    r.push_vehicle("stand-by", "open");
    r.pump();
    assert!(
        !r.svc.reader(0).enabled,
        "an absent aux value engaged the latch"
    );

    // Malformed text: same negative result.
    r.push_vehicle("stand-by", "closed");
    r.pump();
    r.push_val(StateKey::AuxBattery, "voltage", Val::Text("abc".into()));
    r.pump();
    r.push_vehicle("stand-by", "open");
    r.pump();
    assert!(
        !r.svc.reader(0).enabled,
        "malformed aux text engaged the latch"
    );

    // A bad reading must not poison the path: the next numeric one still lands.
    r.push_vehicle("stand-by", "closed");
    r.pump();
    r.push_val(StateKey::AuxBattery, "voltage", Val::Text("11000".into()));
    r.pump();
    r.push_vehicle("stand-by", "open");
    r.pump();
    assert!(
        r.svc.reader(0).enabled,
        "a valid reading after a malformed one did not engage the latch"
    );
}

/// Writer guard: a normal pack-activation cycle (pack present, seatbox closed,
/// service enabled) on a bus with no aux/cb state must not create either key.
/// They belong to `scootie-bluetooth`; the battery service only reads aux.
#[test]
fn battery_cycle_never_creates_aux_or_cb_state() {
    let mut r = rig();
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.start();

    let mut wrote_on = false;
    let mut waited = 0;
    while waited < 4_000 {
        r.advance(100);
        waited += 100;
        if r.dev.count(CMD_ON) > 0 {
            wrote_on = true;
            break;
        }
    }
    assert!(
        wrote_on,
        "pack-activation cycle did not reach the ON write (log={:?})",
        &r.dev.log[r.dev.log.len().saturating_sub(12)..]
    );
    r.advance(2_000);
    r.pump();

    assert!(
        !r.hash(StateKey::Battery0).is_empty(),
        "precondition: the cycle published no battery:0 state"
    );
    for key in [StateKey::AuxBattery, StateKey::CbBattery] {
        let fields = r.hash(key);
        assert!(
            fields.is_empty(),
            "scootie-battery wrote {key:?} fields {fields:?}; the producer is bluetooth-service"
        );
    }
}

/// The registry is the single owner annotation consumers see (`scootie-cli keys`);
/// aux/cb are produced by bluetooth-service, not this service.
#[test]
fn aux_and_cb_are_annotated_as_bluetooth_service_owned() {
    let reg = scootie_bus::state_keys_capnp::REGISTRY
        .get()
        .expect("registry");
    let mut owners = Vec::new();
    for d in reg.iter() {
        owners.push((
            d.get_key().expect("key"),
            d.get_owner()
                .expect("owner")
                .to_str()
                .expect("utf8 owner")
                .to_string(),
        ));
    }
    for key in [StateKey::AuxBattery, StateKey::CbBattery] {
        let owner = owners
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, o)| o.as_str());
        assert_eq!(
            owner,
            Some("bluetooth-service"),
            "{key:?} must be annotated as bluetooth-service-owned"
        );
    }
}
