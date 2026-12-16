//! Settings hot-reload, aux-low latch and voltage-delta boundary rules.
//!
//! The system under test is the shipped `scootie_battery::Service` over a real
//! in-process `scootie_bus::broker::Broker`; only the PN7150 hardware is
//! scripted. Settings are pushed through the same broker the service reads.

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
        "scootie-battery-settings-{}-{nanos}-{seq}",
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
const CMD_ON: &str = "cmd:50505050";
const CMD_OFF: &str = "cmd:cafef00d";

fn blocks(voltage: u16, state: u32) -> [Vec<u8>; 3] {
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&(-40i16).to_le_bytes());
    s0.push(1);
    s0.push(0);
    s0.extend_from_slice(&90u16.to_le_bytes());
    s0.extend_from_slice(&100u16.to_le_bytes());
    s0.extend_from_slice(&0u16.to_le_bytes());
    s0.push(25);
    s0.push(25);
    s0.push(99);
    s0.push(0);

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

fn frame(state: u32) -> [Vec<u8>; 3] {
    blocks(58_000, state)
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

    fn reads(&self) -> usize {
        self.log.iter().filter(|l| l.starts_with("rd:")).count()
    }
}

impl NfcDevice for Dev {
    fn initialize(&mut self, _dev: usize) -> Result<(), NfcError> {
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
    fn detect_tags(&mut self, _dev: usize) -> Result<Vec<Tag>, NfcError> {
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
    client: Client,
    busconn: Client,
    svc: Service,
    dev: Dev,
    now: u64,
}

fn cfg() -> ServiceConfig {
    ServiceConfig {
        heartbeat_timeout_ms: 40_000,
        update_on_ms: 40_000,
        off_update_time_ms: 1_800_000,
    }
}

/// A service with no readers: drives the settings/aux/delta rules only.
fn bare_rig() -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    Rig {
        _bus: bus,
        client,
        busconn,
        svc: Service::new(cfg()),
        dev: Dev::default(),
        now: 0,
    }
}

fn active_rig() -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    Rig {
        _bus: bus,
        client,
        busconn,
        svc: Service::with_readers(cfg(), vec![Reader::new(0, Role::Active, true, 0)]),
        dev: Dev::default(),
        now: 0,
    }
}

fn two_reader_rig() -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    Rig {
        _bus: bus,
        client,
        busconn,
        svc: Service::with_readers(
            cfg(),
            vec![
                Reader::new(0, Role::Active, true, 0),
                Reader::new(1, Role::Inactive, false, 0),
            ],
        ),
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

    fn push_aux(&mut self, mv: u64) {
        self.client
            .state_push(
                StateKey::AuxBattery,
                &[("voltage".to_string(), Val::Text(mv.to_string()))],
            )
            .unwrap();
    }

    fn push_setting(&mut self, key: &str, value: &str) {
        self.client
            .state_push(
                StateKey::Settings,
                &[(key.to_string(), Val::Text(value.to_string()))],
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
}

// -------------------------------------------------------------- aux latch

/// No aux reading exists at start: the override must stay off (and the first
/// reading is the one that establishes it, judged against exit).
#[test]
fn aux_override_is_off_until_the_first_reading() {
    let mut r = active_rig();
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(S_ACTIVE), true);
    r.start();
    r.advance(3_000);
    assert!(r.dev.count(CMD_ON) > 0, "precondition: pack active");
    assert!(!r.svc.live.aux_low_keep_active);
    assert!(!r.svc.live.aux_low_evaluated);

    // Without a reading the override is off, so the open powers the pack down.
    r.push_vehicle("stand-by", "open");
    r.pump();
    r.dev.inject(&frame(S_IDLE), true);
    r.advance(1_500);
    assert_eq!(
        r.dev.count(CMD_OFF),
        1,
        "no aux reading must leave the override off"
    );
}

/// The first valid reading is judged against exit: a value inside the
/// Enter..Exit band engages, and an open then sends no OFF.
#[test]
fn first_reading_is_judged_against_exit() {
    let mut r = active_rig();
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(S_ACTIVE), true);
    r.start();
    r.advance(3_000);
    assert!(r.dev.count(CMD_ON) > 0, "precondition: pack active");

    r.push_aux(11_700);
    r.pump();
    assert!(
        r.svc.live.aux_low_keep_active,
        "11 700 mV is below exit, so the first reading engages"
    );
    // Let the latch-change restart walk the reader back to the heartbeat loop
    // before the seatbox reports.
    r.advance(1_500);

    r.push_vehicle("stand-by", "open");
    r.pump();
    r.dev.inject(&frame(S_IDLE), true);
    r.advance(1_500);
    assert_eq!(
        r.dev.count(CMD_OFF),
        0,
        "override engaged: the open must not power the pack down"
    );
}

#[test]
fn aux_latch_hysteresis_and_immediate_threshold_reload() {
    let mut r = bare_rig();
    r.start();

    r.push_aux(11_700);
    r.pump();
    assert!(r.svc.live.aux_low_keep_active, "first reading vs exit");
    assert!(r.svc.live.aux_low_evaluated);

    // Engaged: the whole Enter..Exit band keeps it engaged.
    r.push_aux(11_500);
    r.pump();
    assert!(r.svc.live.aux_low_keep_active, "11 500 stays engaged");
    r.push_aux(11_999);
    r.pump();
    assert!(r.svc.live.aux_low_keep_active, "11 999 stays engaged");
    r.push_aux(12_000);
    r.pump();
    assert!(!r.svc.live.aux_low_keep_active, "12 000 disengages");

    // Disengaged: only below enter re-engages.
    r.push_aux(11_500);
    r.pump();
    assert!(
        !r.svc.live.aux_low_keep_active,
        "11 500 is not below enter, so it stays disengaged"
    );
    r.push_aux(11_499);
    r.pump();
    assert!(r.svc.live.aux_low_keep_active, "11 499 re-engages");

    // A threshold change re-evaluates the current reading at once.
    r.push_aux(11_700);
    r.pump();
    assert!(r.svc.live.aux_low_keep_active, "11 700 stays engaged");

    r.push_setting("scooter.battery-aux-low-keep-active-exit-mv", "11600");
    r.pump();
    assert!(
        !r.svc.live.aux_low_keep_active,
        "exit lowered below the current reading must disengage immediately"
    );

    r.push_setting("scooter.battery-aux-low-keep-active-enter-mv", "11800");
    r.pump();
    assert!(
        r.svc.live.aux_low_keep_active,
        "enter raised above the current reading must engage immediately"
    );

    // A change that does not flip the latch leaves it untouched.
    r.push_setting("scooter.battery-aux-low-keep-active-exit-mv", "11900");
    r.pump();
    assert!(
        r.svc.live.aux_low_keep_active,
        "exit change above the reading must keep an engaged latch engaged"
    );
    r.push_setting("scooter.battery-aux-low-keep-active-enter-mv", "11000");
    r.pump();
    assert!(
        r.svc.live.aux_low_keep_active,
        "enter change below the reading must not flip an engaged latch"
    );
}

// ------------------------------------------------------- keep-active reload

/// Hot-reloading keep-active restarts active readers and the next seatbox
/// open must not send OFF.
#[test]
fn keep_active_hot_reload_suppresses_the_next_off() {
    let mut r = active_rig();
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(S_ACTIVE), true);
    r.start();
    r.advance(3_000);
    assert!(r.dev.count(CMD_ON) > 0, "precondition: pack active");
    assert!(!r.svc.live.keep_active_on_seatbox_open);

    r.push_setting("scooter.battery-keep-active-on-seatbox-open", "true");
    r.pump();
    assert!(r.svc.live.keep_active_on_seatbox_open);
    // The reload restarts the active reader; let it settle before the open.
    let reads = r.dev.reads();
    r.advance(500);
    assert!(
        r.dev.reads() > reads,
        "keep-active reload must restart the active reader"
    );
    r.advance(1_000);

    r.push_vehicle("stand-by", "open");
    r.pump();
    r.dev.inject(&frame(S_IDLE), true);
    r.advance(1_500);
    assert_eq!(
        r.dev.count(CMD_OFF),
        0,
        "keep-active reloaded: the open must not send OFF"
    );
}

// ---------------------------------------------------------- voltage delta

fn push_battery(r: &mut Rig, key: StateKey, mv: u64) {
    r.client
        .state_push(key, &[("voltage".to_string(), Val::Text(mv.to_string()))])
        .unwrap();
}

#[test]
fn max_voltage_delta_hot_reloads_through_pump() {
    let mut r = bare_rig();
    r.start();
    assert_eq!(r.svc.live.max_voltage_delta_mv, 1_000);

    r.push_setting("scooter.max-voltage-delta", "0");
    r.pump();
    assert_eq!(r.svc.live.max_voltage_delta_mv, 0);

    r.push_setting("scooter.max-voltage-delta", "10000");
    r.pump();
    assert_eq!(r.svc.live.max_voltage_delta_mv, 10_000);
}

/// An unavailable settings read leaves the configured secondary-pack role
/// untouched. Persistent settings themselves cannot expire.
#[test]
fn an_unavailable_dual_battery_setting_leaves_slot_one_untouched() {
    let mut r = two_reader_rig();
    r.push_vehicle("stand-by", "closed");
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Inactive);

    // Role eligibility is distinct from safe activation. Cached bus voltages
    // cannot change the role or supply; raw measurements gate every ON.
    push_battery(&mut r, StateKey::Battery0, 50_000);
    push_battery(&mut r, StateKey::Battery1, 52_000);
    r.push_setting("scooter.dual-battery", "true");
    r.pump();
    assert!(r.svc.live.dual_battery);
    assert_eq!(
        r.svc.reader(1).role,
        Role::Active,
        "precondition: preference updated, admission remains independently gated"
    );

    // The packs become compatible; nothing re-runs the handler yet.
    push_battery(&mut r, StateKey::Battery1, 50_500);

    // A closed broker connection models an unavailable read without deleting
    // durable settings or weakening the broker's no-expiry contract.
    let offline_path = r._bus.dir.join("offline.sock");
    let listener = std::os::unix::net::UnixListener::bind(&offline_path).unwrap();
    let mut offline = Client::connect(&offline_path).unwrap();
    let (peer, _) = listener.accept().unwrap();
    drop(peer);
    drop(listener);
    assert!(offline.state_get(StateKey::Settings).is_err());
    r.svc.pump(&mut offline, &mut r.dev);
    assert!(r.svc.live.dual_battery);
    assert_eq!(
        r.client
            .state_get(StateKey::Settings)
            .unwrap()
            .get("scooter.dual-battery"),
        Some(&Val::Text("true".into())),
        "the connection outage must not erase the persisted preference"
    );

    assert_eq!(
        r.svc.reader(1).role,
        Role::Active,
        "an unavailable dual-battery setting must leave the configured role untouched"
    );
}

/// A latch change restarts the active reader (the FSM re-walks through the
/// presence check); a threshold edit that leaves the latch alone must not.
#[test]
fn aux_latch_restarts_active_readers_only_on_a_flip() {
    let mut r = active_rig();
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(S_ACTIVE), true);
    r.start();
    r.advance(3_000);
    assert!(r.dev.count(CMD_ON) > 0, "precondition: pack active");

    r.push_aux(11_700);
    r.pump();
    let reads = r.dev.reads();
    r.advance(500);
    assert!(
        r.dev.reads() > reads,
        "engaging the latch must restart the active reader"
    );
    r.advance(2_000); // let the restart settle back into the heartbeat loop

    let reads = r.dev.reads();
    r.push_setting("scooter.battery-aux-low-keep-active-exit-mv", "11900");
    r.pump();
    r.advance(500);
    assert_eq!(
        r.dev.reads(),
        reads,
        "a threshold change with no latch flip must not restart"
    );

    r.push_setting("scooter.battery-aux-low-keep-active-exit-mv", "11000");
    r.pump();
    r.advance(500);
    assert!(
        r.dev.reads() > reads,
        "a latch flip must restart the active reader"
    );
}

/// The production input path: one subscription feeds the watched hashes, and a
/// worker only re-applies them when the mirror's generation moves. Without it
/// every worker re-read three hashes four times a second.
#[test]
fn the_input_mirror_follows_only_the_watched_fields() {
    let bus = start_bus();
    let mut client = bus.connect();
    let stop = scootie_bus::StopHandle::new().unwrap();
    let mirror = scootie_battery::mirror::BusMirror::start(&bus.socket, stop);
    let seen = mirror.wait(0, Duration::from_secs(5));
    assert_ne!(seen, 0, "the mirror never completed its initial seed");

    // Seed values are already present in the snapshot.
    client
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("parked".into())),
                ("seatbox:lock".into(), Val::Text("closed".into())),
            ],
        )
        .unwrap();

    // The change may arrive as more than one delta; wait for it to be visible,
    // then take a quiet baseline.
    let parked = Val::Text("parked".into());
    let mut visible = false;
    for _ in 0..500 {
        if mirror.snapshot().vehicle.get("state") == Some(&parked) {
            visible = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(visible, "the vehicle hash is not tracked");
    let mut baseline = mirror.generation();
    assert_ne!(baseline, seen, "a watched field did not wake the mirror");
    for _ in 0..20 {
        let next = mirror.wait(baseline, Duration::from_millis(100));
        if next == baseline {
            break;
        }
        baseline = next;
    }

    // An unwatched field of a watched hash must not bump the generation, and
    // surviving the broker's 1 s `"broker idle"` read slice must stay quiet
    // without re-subscribing or waking workers.
    client
        .state_push(
            StateKey::Vehicle,
            &[("main-power".into(), Val::Text("on".into()))],
        )
        .unwrap();
    assert_eq!(
        mirror.wait(baseline, Duration::from_millis(1_500)),
        baseline,
        "a quiet bus or unwatched field woke the mirror"
    );
}
