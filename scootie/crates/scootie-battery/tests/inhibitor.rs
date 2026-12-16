//! Per-reader suspend-inhibitor membership (`power:inhibits`).
//!
//! Each slot must hold its own `scootie-battery:<index>` member so that one
//! reader's release cannot drop the other's protection. The service, the bus
//! (a real in-process broker) and the FSM are the shipped code; only the PN7150
//! is scripted. The scripted device also snapshots the inhibitor set from a
//! second bus connection at each HAL write, which is the only instant a reader
//! holds a member for a reason other than `WaitArrival`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scootie_battery::bus::SET_POWER_INHIBITS;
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

const S_IDLE: u32 = 0xB916_4828;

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
        "scootie-battery-inhibitor-{}-{nanos}-{seq}",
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

fn blocks(voltage: u16, charge: u8, state: u32) -> [Vec<u8>; 3] {
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&(-40i16).to_le_bytes());
    s0.push(1);
    s0.push(0);
    s0.extend_from_slice(&(charge as u16).to_le_bytes());
    s0.extend_from_slice(&100u16.to_le_bytes());
    s0.extend_from_slice(&0u16.to_le_bytes());
    s0.extend_from_slice(&[25, 25, 99, 0]);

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

struct Dev {
    /// A second connection: the scripted HAL inspects `power:inhibits` while
    /// the reader is inside a write.
    probe: Client,
    present: [bool; 2],
    init_err: [bool; 2],
    detect_err: [Option<NfcError>; 2],
    blocks: [Vec<u8>; 3],
    /// `(reader index, members visible at the write)`.
    write_views: Vec<(usize, Vec<String>)>,
    /// `(reader index, members visible at each HAL initialize)`. The first
    /// initialize happens after startup reconciliation but before the reader
    /// enters `WaitArrival`, so it observes the set untouched by any reader.
    init_views: Vec<(usize, Vec<String>)>,
}

impl Dev {
    fn members(&mut self) -> Vec<String> {
        self.probe.set_all(SET_POWER_INHIBITS).unwrap()
    }

    fn has(&mut self, member: &str) -> bool {
        self.members().iter().any(|m| m == member)
    }
}

impl NfcDevice for Dev {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        let members = self.members();
        self.init_views.push((dev, members));
        if self.init_err[dev] {
            return Err(NfcError::Hal);
        }
        Ok(())
    }
    fn deinitialize(&mut self, _dev: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn start_discovery(&mut self, _dev: usize, _period_ms: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn stop_discovery(&mut self, _dev: usize) -> Result<(), NfcError> {
        Ok(())
    }
    fn select_tag(&mut self, _dev: usize, _index: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError> {
        if let Some(e) = self.detect_err[dev].take() {
            return Err(e);
        }
        Ok(if self.present[dev] {
            vec![Tag {
                uid: vec![0x04, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01],
                t2t: true,
            }]
        } else {
            vec![]
        })
    }
    fn wait_event(&mut self, _dev: usize, _timeout_ms: u32) -> Result<bool, NfcError> {
        Ok(true)
    }
    fn read_binary(&mut self, _dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        Ok(match address {
            0x0300 => self.blocks[0].clone(),
            0x0310 => self.blocks[1].clone(),
            0x0320 => self.blocks[2].clone(),
            _ => Vec::new(),
        })
    }
    fn write_binary(&mut self, dev: usize, _address: u16, _data: &[u8]) -> Result<(), NfcError> {
        let members = self.members();
        self.write_views.push((dev, members));
        Ok(())
    }
}

// ------------------------------------------------------------------ driving

struct Rig {
    _bus: Bus,
    busconn: Client,
    svc: Service,
    dev: Dev,
    now: u64,
}

fn cfg(heartbeat_ms: u64, off_ms: u64) -> ServiceConfig {
    ServiceConfig {
        heartbeat_timeout_ms: heartbeat_ms,
        update_on_ms: heartbeat_ms,
        off_update_time_ms: off_ms,
    }
}

fn rig(seatbox: &str) -> Rig {
    let bus = start_bus();
    let mut busconn = bus.connect();
    let probe = bus.connect();
    let svc = Service::with_readers(
        cfg(1_000, 1_800_000),
        vec![
            Reader::new(0, Role::Active, true, 0),
            Reader::new(1, Role::Inactive, true, 0),
        ],
    );
    let dev = Dev {
        probe,
        present: [false, false],
        init_err: [false, false],
        detect_err: [None, None],
        blocks: blocks(58_000, 90, S_IDLE),
        write_views: Vec::new(),
        init_views: Vec::new(),
    };
    busconn
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".to_string(), Val::Text("stand-by".to_string())),
                ("seatbox:lock".to_string(), Val::Text(seatbox.to_string())),
            ],
        )
        .unwrap();
    Rig {
        _bus: bus,
        busconn,
        svc,
        dev,
        now: 0,
    }
}

impl Rig {
    fn start(&mut self) {
        self.svc.start(&mut self.busconn, &mut self.dev);
    }

    fn advance(&mut self, ms: u64) {
        self.now += ms;
        self.svc
            .advance_to(self.now, &mut self.busconn, &mut self.dev);
    }

    /// Drive both readers into `TagAbsent`, then force a HAL detect error on
    /// reader 0 at 1 100 ms and on reader 1 at 1 200 ms + `extra_ms`. Both
    /// re-enter `WaitArrival` after `T_REINIT` (2 s), so their inhibitor
    /// windows overlap: 3 100–3 600 and 3 200+`extra`–3 700+`extra`.
    fn stage_staggered_wait_arrival(&mut self, extra_ms: u64) {
        self.start();
        self.advance(1_000);
        self.dev.detect_err[0] = Some(NfcError::Hal);
        self.advance(100);
        self.advance(extra_ms);
        self.dev.detect_err[1] = Some(NfcError::Hal);
        self.advance(100);
        assert_eq!(self.svc.reader(0).state(), St::NfcReaderOff);
        assert_eq!(self.svc.reader(1).state(), St::NfcReaderOff);
    }
}

// ------------------------------------------------------------------- tests

/// Requirement 1: each reader holds `scootie-battery:<index>`, not one
/// shared member. Both readers start in `WaitArrival`, so both members exist.
#[test]
fn each_reader_holds_its_own_inhibitor_member() {
    let mut r = rig("closed");
    r.start();

    let mut members = r.dev.members();
    members.sort();
    assert_eq!(
        members,
        vec!["scootie-battery:0", "scootie-battery:1"],
        "both readers must hold their own indexed member"
    );
    assert_eq!(r.svc.reader(0).state(), St::WaitArrival);
    assert_eq!(r.svc.reader(1).state(), St::WaitArrival);
}

/// Requirement 2: releasing one member never clears the other. Reader 0 leaves
/// `WaitArrival` at 3 600 ms (releasing `:0`) while reader 1's window runs to
/// 3 700 ms (`:1` must survive). The seatbox is open so the empty-slot wait is
/// the controller's fast period (100 ms); with it closed the idle window is the
/// 2.5 s discovery period and this two-reader stagger cannot occur.
#[test]
fn releasing_one_reader_does_not_clear_the_others_member() {
    let mut r = rig("open");
    r.stage_staggered_wait_arrival(0);

    r.advance(1_900); // 3 100: reader 0 is back in WaitArrival.
    assert_eq!(r.svc.reader(0).state(), St::WaitArrival);
    assert!(r.dev.has("scootie-battery:0"), "reader 0 did not re-take");

    r.advance(100); // 3 200: reader 1 joins.
    assert_eq!(r.svc.reader(1).state(), St::WaitArrival);
    assert!(r.dev.has("scootie-battery:0"));
    assert!(r.dev.has("scootie-battery:1"), "reader 1 did not take");

    r.advance(400); // 3 600: reader 0 departs, reader 1 still holds.
    assert_eq!(r.svc.reader(0).state(), St::TagAbsent);
    assert!(
        !r.dev.has("scootie-battery:0"),
        "reader 0's departure did not release its own member"
    );
    assert!(
        r.dev.has("scootie-battery:1"),
        "reader 0's release cleared reader 1's member"
    );

    r.advance(100); // 3 700: reader 1 departs too.
    assert!(!r.dev.has("scootie-battery:1"));
}

/// Requirement 4: take/release call sites are unchanged, so the write path
/// holds only while writing and releases only the writer's member.
#[test]
fn the_write_path_releases_only_the_writers_member() {
    let mut r = rig("open");
    r.stage_staggered_wait_arrival(100);

    // Reader 0 re-enters TagAbsent at 3 600; present its pack and let the poll
    // at 3 700 drive it through a read into the `SendOpened` write. Reader 1 is
    // still in WaitArrival until 3 800.
    r.advance(2_300);
    assert_eq!(r.svc.reader(0).state(), St::TagAbsent);
    r.dev.present[0] = true;
    r.advance(100); // 3 700

    let view = r
        .dev
        .write_views
        .iter()
        .find(|(dev, _)| *dev == 0)
        .expect("reader 0 did not write after the tag arrived");
    assert!(
        view.1.iter().any(|m| m == "scootie-battery:0"),
        "the writer did not hold its own member across the write: {:?}",
        view.1
    );
    assert!(
        view.1.iter().any(|m| m == "scootie-battery:1"),
        "the write path cleared the other reader's member: {:?}",
        view.1
    );
    assert!(
        !r.dev.has("scootie-battery:0"),
        "the writer's member was not released after the write"
    );
    assert!(
        r.dev.has("scootie-battery:1"),
        "the write released a member it does not own"
    );

    r.advance(100); // 3 800: reader 1 departs.
    assert!(!r.dev.has("scootie-battery:1"));
}

/// Requirement 3: a crashed run leaves both members behind; startup removes
/// both before any reader starts.
#[test]
fn startup_reconciles_both_stale_members() {
    let mut r = rig("closed");
    for member in ["scootie-battery:0", "scootie-battery:1"] {
        r.dev.probe.set_add(SET_POWER_INHIBITS, member).unwrap();
    }
    // A failing HAL keeps every reader out of a working `WaitArrival` cycle,
    // but each reader still takes and releases its member on the way through;
    // the final set is therefore empty either way. The observation that
    // pins reconciliation is the first HAL `initialize`: it runs after the
    // startup sweep and before the reader takes its member.
    r.dev.init_err = [true, true];
    r.start();

    let (dev, members) = r
        .dev
        .init_views
        .first()
        .cloned()
        .expect("start did not initialize the HAL");
    assert_eq!(dev, 0, "reader 1 initialized before reader 0");
    assert_eq!(
        members,
        Vec::<String>::new(),
        "startup handed a stale per-reader member to the first reader"
    );
}

/// `stop` releases each reader's own suspend-inhibitor member.
#[test]
fn stop_releases_each_readers_member() {
    let mut r = rig("closed");
    r.start();
    assert!(r.dev.has("scootie-battery:0"));
    assert!(r.dev.has("scootie-battery:1"));

    r.svc.stop(&mut r.busconn, &mut r.dev);
    assert_eq!(r.dev.members(), Vec::<String>::new());
}
