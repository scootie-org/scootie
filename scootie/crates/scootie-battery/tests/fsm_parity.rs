//! FSM parity residuals: the inactive check's seatbox-open branch and the
//! restart request's state gate.
//!
//! The system under test is the shipped `scootie_battery::Service`/`Reader`; the
//! bus is a real in-process broker and only the PN7150 is scripted.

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

fn start_bus() -> Bus {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scootie-battery-fsm-{}-{nanos}-{seq}",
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

const S_IDLE: u32 = 0xB916_4828;
const S_ACTIVE: u32 = 0xC658_3518;
const S_UNKNOWN: u32 = 0xDEAD_BEEF;

const CMD_OFF: &str = "cmd:cafef00d";
const CMD_OPENED: &str = "cmd:48525259";

fn blocks(voltage: u16, charge: u8, state: u32) -> [Vec<u8>; 3] {
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&(-40i16).to_le_bytes());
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
    s2.extend_from_slice(&[24u8, 24]);

    [s0, s1, s2]
}

/// Per-slot scripted controller: each slot has its own tag presence and frame,
/// and every hardware action is logged as `nfc:<slot>:<action>`.
#[derive(Default)]
struct Dev {
    log: Vec<String>,
    present: [bool; 2],
    blocks: [Option<[Vec<u8>; 3]>; 2],
}

impl Dev {
    fn inject(&mut self, dev: usize, f: [Vec<u8>; 3], present: bool) {
        self.blocks[dev] = Some(f);
        self.present[dev] = present;
    }

    fn count(&self, dev: usize, action: &str) -> usize {
        let line = format!("nfc:{dev}:{action}");
        self.log.iter().filter(|l| **l == line).count()
    }

    fn wrote(&self, dev: usize, cmd: &str) -> bool {
        let line = format!("nfc:{dev}:{cmd}");
        self.log.contains(&line)
    }
}

impl NfcDevice for Dev {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.log.push(format!("nfc:{dev}:init"));
        Ok(())
    }
    fn deinitialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.log.push(format!("nfc:{dev}:deinit"));
        Ok(())
    }
    fn start_discovery(&mut self, dev: usize, _period_ms: u32) -> Result<(), NfcError> {
        self.log.push(format!("nfc:{dev}:discovery"));
        Ok(())
    }
    fn stop_discovery(&mut self, dev: usize) -> Result<(), NfcError> {
        self.log.push(format!("nfc:{dev}:stopdisc"));
        Ok(())
    }
    fn select_tag(&mut self, dev: usize, _index: u32) -> Result<(), NfcError> {
        self.log.push(format!("nfc:{dev}:select"));
        Ok(())
    }
    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError> {
        if self.present[dev] {
            Ok(vec![Tag {
                uid: vec![0x04, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01],
                t2t: true,
            }])
        } else {
            Ok(vec![])
        }
    }
    fn wait_event(&mut self, _dev: usize, _timeout_ms: u32) -> Result<bool, NfcError> {
        Ok(true)
    }
    fn read_binary(&mut self, dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        Ok(match (self.blocks[dev].as_ref(), address) {
            (Some(b), 0x0300) => b[0].clone(),
            (Some(b), 0x0310) => b[1].clone(),
            (Some(b), 0x0320) => b[2].clone(),
            _ => Vec::new(),
        })
    }
    fn write_binary(&mut self, dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError> {
        if address == 0x0330 && data.len() == 4 {
            let word = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            self.log.push(format!("nfc:{dev}:cmd:{word:08x}"));
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ driving

struct Rig {
    _bus: Bus,
    client: Client,
    busconn: Client,
    svc: Service,
    dev: Dev,
    now: u64,
}

fn cfg() -> ServiceConfig {
    ServiceConfig {
        heartbeat_timeout_ms: 1_000,
        update_on_ms: 1_000,
        off_update_time_ms: 1_800_000,
    }
}

fn rig(readers: Vec<Reader>) -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    Rig {
        _bus: bus,
        client,
        busconn,
        svc: Service::with_readers(cfg(), readers),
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

    fn push(&mut self, key: StateKey, field: &str, value: &str) {
        self.client
            .state_push(key, &[(field.to_string(), Val::Text(value.to_string()))])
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
}

// ------------------------------------------------------------------- tests

/// An inactive slot is anything but `active`: an unrecognised status state word
/// must take the seatbox-open branch (`SEATBOX_OPENED`), not the OFF command
/// or the heartbeat.
#[test]
fn unrecognised_state_word_counts_as_inactive_on_seatbox_open() {
    let mut r = rig(vec![Reader::new(0, Role::Active, true, 0)]);
    r.push_vehicle("stand-by", "open");
    r.dev.inject(0, blocks(58_000, 90, S_UNKNOWN), true);
    r.start();
    r.advance(2_500);

    assert_eq!(
        r.svc.reader(0).bms_state().as_str(),
        "unknown",
        "precondition: the state word was not decoded as unknown"
    );
    assert!(
        r.dev.wrote(0, CMD_OPENED),
        "an unrecognised state did not follow SEATBOX_OPENED; log={:?}",
        r.dev.log
    );
    assert!(
        !r.dev.wrote(0, CMD_OFF),
        "the OFF branch was taken for a state that is not active; log={:?}",
        r.dev.log
    );
}

/// `check_inactive` is a pure predicate: opening the seatbox on a pack that
/// reports `active` raises no fault 32.
///
/// Keep-active stays off on purpose: with it set, CondOff diverts to Heartbeat
/// and `CondStateOk`'s `set_fault(32, false)` cancels any pending debounce.
#[test]
fn seatbox_open_on_an_active_pack_raises_no_fault_32() {
    let mut r = rig(vec![Reader::new(0, Role::Active, true, 0)]);
    r.push_vehicle("stand-by", "open");
    r.dev.inject(0, blocks(58_000, 90, S_ACTIVE), true);
    r.start();
    r.advance(9_000);

    assert_eq!(
        r.svc.reader(0).bms_state().as_str(),
        "active",
        "precondition: the status frame was not decoded as active"
    );
    assert!(
        !r.client.set_has("battery:0:fault", "32").unwrap(),
        "fault 32 was raised for an active pack on seatbox open; log={:?}",
        r.dev.log
    );
}

/// A restart request is only queued in a settled tag-present state. A
/// dual-battery change while the slot sits in `TagAbsent` must not restart
/// discovery.
#[test]
fn restart_is_not_queued_from_tag_absent() {
    let mut r = rig(vec![
        Reader::new(0, Role::Active, true, 0),
        Reader::new(1, Role::Inactive, false, 0),
    ]);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(0, blocks(58_000, 90, S_IDLE), true);
    r.start();
    r.advance(2_500);
    assert_eq!(
        r.svc.reader(1).state(),
        St::TagAbsent,
        "precondition: slot 1 is not in TagAbsent; log={:?}",
        r.dev.log
    );

    let discoveries = r.dev.count(1, "discovery");
    r.push(StateKey::Settings, "scooter.dual-battery", "true");
    r.pump();
    assert_eq!(r.svc.reader(1).role, Role::Active, "setting not applied");
    r.advance(1_000);

    assert_eq!(
        r.dev.count(1, "discovery"),
        discoveries,
        "a dual-battery change restarted discovery from TagAbsent; log={:?}",
        r.dev.log
    );
}
