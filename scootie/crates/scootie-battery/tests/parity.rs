//! End-to-end behavioural tests for `scootie-battery`.
//!
//! The system under test is `scootie_battery::Service` against a real
//! in-process `scootie_bus::broker::Broker`; only the PN7150 hardware is
//! scripted, driven by a deterministic virtual clock.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scootie_battery::bus::SET_POWER_INHIBITS;
use scootie_battery::config::{Role, ServiceConfig};
use scootie_battery::device::{NfcDevice, NfcError, Tag};
use scootie_battery::reader::St;
use scootie_battery::{Reader, Service};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::{Client, Notification};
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

/// A real broker in this process, seeded and bound exactly like `scootie-broker`
/// (settings are seeded before the socket is bound).
fn start_bus() -> Bus {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scootie-battery-parity-{}-{nanos}-{seq}",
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

const S_ASLEEP: u32 = 0xA498_3474;
const S_IDLE: u32 = 0xB916_4828;
const S_ACTIVE: u32 = 0xC658_3518;

const CMD_ON: &str = "cmd:50505050";
const CMD_OPENED: &str = "cmd:48525259";
const CMD_CLOSED: &str = "cmd:4d4b4d4b";

/// Build the three 16-byte status blocks (the harness's encoder, verbatim).
fn blocks(
    voltage: u16,
    current: i16,
    charge: u8,
    state: u32,
    fault: u16,
    temps: [i8; 4],
    low_soc: bool,
) -> [Vec<u8>; 3] {
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&current.to_le_bytes());
    s0.push(1);
    s0.push(0);
    s0.extend_from_slice(&(charge as u16).to_le_bytes());
    s0.extend_from_slice(&100u16.to_le_bytes());
    s0.extend_from_slice(&fault.to_le_bytes());
    s0.push(temps[0] as u8);
    s0.push(temps[1] as u8);
    s0.push(99);
    s0.push(if low_soc { 1 } else { 0 });

    let mut s1 = Vec::with_capacity(16);
    s1.extend_from_slice(&state.to_le_bytes());
    s1.extend_from_slice(b"UNU-TEST-0001");

    let mut s2 = Vec::with_capacity(16);
    s2.extend_from_slice(b"ABCD");
    s2.extend_from_slice(b"20240115");
    s2.extend_from_slice(&7u16.to_le_bytes());
    s2.push(temps[2] as u8);
    s2.push(temps[3] as u8);

    [s0, s1, s2]
}

fn frame(voltage: u16, charge: u8, state: u32) -> [Vec<u8>; 3] {
    blocks(voltage, -40, charge, state, 0, [25, 25, 24, 24], false)
}

#[derive(Default)]
struct Dev {
    log: Vec<String>,
    present: bool,
    blocks: [Vec<u8>; 3],
    read_err: Option<NfcError>,
    detect_err: Option<NfcError>,
    start_err: bool,
    init_err: bool,
    /// Fail `initialize` once `read_binary` has been called this many times.
    init_err_after_reads: Option<u64>,
    select_err: Option<NfcError>,
    stop_err: Option<NfcError>,
    write_err: Option<NfcError>,
    /// Fail this many `SeatboxClosed` (`0x4D4B4D4B`) writes with `Transient`.
    fail_closed_writes: usize,
    /// Transition the scripted pack to `S_ACTIVE` once `On` (`0x50505050`) is written.
    activate_on_on: bool,
    read_binaries: u64,
    /// Discover the tag as something other than a Type 2 Tag (a phone/card).
    foreign: bool,
    /// A second bus connection so the scripted HAL can read `power:inhibits`
    /// from inside `initialize`.
    probe: Option<Client>,
    /// `(reader index, members visible at each HAL initialize)`.
    init_views: Vec<(usize, Vec<String>)>,
}

impl Dev {
    fn inject(&mut self, f: &[Vec<u8>; 3], present: bool) {
        self.blocks = [f[0].clone(), f[1].clone(), f[2].clone()];
        self.present = present;
    }

    fn count(&self, line: &str) -> usize {
        self.log.iter().filter(|l| *l == line).count()
    }

    fn wrote(&self, cmd: &str) -> bool {
        self.count(cmd) > 0
    }
}

impl NfcDevice for Dev {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.log.push("init".into());
        let members = match self.probe.as_mut() {
            Some(p) => p.set_all(SET_POWER_INHIBITS).unwrap_or_default(),
            None => Vec::new(),
        };
        self.init_views.push((dev, members));
        let too_many = self
            .init_err_after_reads
            .is_some_and(|n| self.read_binaries >= n);
        if self.init_err || too_many {
            return Err(NfcError::Hal);
        }
        Ok(())
    }
    fn deinitialize(&mut self, _dev: usize) -> Result<(), NfcError> {
        self.log.push("deinit".into());
        Ok(())
    }
    fn start_discovery(&mut self, _dev: usize, period_ms: u32) -> Result<(), NfcError> {
        self.log.push(format!("disc:{period_ms}"));
        if self.start_err {
            return Err(NfcError::Hal);
        }
        Ok(())
    }
    fn stop_discovery(&mut self, _dev: usize) -> Result<(), NfcError> {
        self.log.push("stopdisc".into());
        match self.stop_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
    fn select_tag(&mut self, _dev: usize, _index: u32) -> Result<(), NfcError> {
        self.log.push("select".into());
        match self.select_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
    fn detect_tags(&mut self, _dev: usize) -> Result<Vec<Tag>, NfcError> {
        self.log.push("detect".into());
        if let Some(e) = self.detect_err {
            return Err(e);
        }
        if self.present {
            Ok(vec![Tag {
                uid: vec![0x04, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01],
                t2t: !self.foreign,
            }])
        } else {
            Ok(vec![])
        }
    }
    fn wait_event(&mut self, _dev: usize, _timeout_ms: u32) -> Result<bool, NfcError> {
        Ok(true)
    }
    fn read_binary(&mut self, _dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        self.read_binaries += 1;
        self.log.push(format!("rd:{address:04x}"));
        if let Some(e) = self.read_err {
            return Err(e);
        }
        Ok(match address {
            0x0300 => self.blocks[0].clone(),
            0x0310 => self.blocks[1].clone(),
            0x0320 => self.blocks[2].clone(),
            _ => Vec::new(),
        })
    }
    fn write_binary(&mut self, _dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError> {
        if let Some(e) = self.write_err {
            self.log.push("wfail".into());
            return Err(e);
        }
        if address == 0x0330 && data.len() == 4 {
            let word = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            if word == 0x4D4B_4D4B && self.fail_closed_writes > 0 {
                self.fail_closed_writes -= 1;
                self.log.push("wfail:closed".into());
                return Err(NfcError::Transient);
            }
            if word == 0x5050_5050 && self.activate_on_on && self.blocks[1].len() >= 4 {
                self.blocks[1][0..4].copy_from_slice(&S_ACTIVE.to_le_bytes());
            }
            self.log.push(format!("cmd:{word:08x}"));
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ driving

struct Rig {
    /// Held so the broker's socket and scratch dir live as long as the rig.
    _bus: Bus,
    client: Client,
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

fn rig(heartbeat_ms: u64, off_ms: u64) -> Rig {
    let bus = start_bus();
    let client = bus.connect();
    let busconn = bus.connect();
    let probe = bus.connect();
    let svc = Service::with_readers(
        cfg(heartbeat_ms, off_ms),
        vec![
            Reader::new(0, Role::Active, true, 0),
            Reader::new(1, Role::Inactive, true, 0),
        ],
    );
    Rig {
        _bus: bus,
        client,
        busconn,
        svc,
        dev: Dev {
            probe: Some(probe),
            ..Dev::default()
        },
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

    fn fault_set_has(&mut self, code: &str) -> bool {
        self.client.set_has("battery:0:fault", code).unwrap()
    }

    /// A second connection subscribed to `events:faults`, so the service's own
    /// RPCs and the topic notifications do not interleave on one socket.
    fn faults_subscriber(&self) -> Client {
        let mut c = self._bus.connect();
        c.topic_subscribe("events:faults", 0).unwrap();
        c
    }

    /// Step the clock; true while the reader never enters `NFCReaderOff`.
    fn stays_out_of_reinit(&mut self, ms: u64, step: u64) -> bool {
        let mut waited = 0;
        while waited < ms {
            self.advance(step);
            waited += step;
            if self.svc.reader(0).state() == St::NfcReaderOff {
                return false;
            }
        }
        true
    }

    fn step_into_reinit(&mut self, max_ms: u64, step: u64) -> bool {
        let mut waited = 0;
        while waited < max_ms {
            self.advance(step);
            waited += step;
            if self.svc.reader(0).state() == St::NfcReaderOff {
                return true;
            }
        }
        false
    }

    /// Advance in `step` ms slices until the next occurrence of `cmd`; returns
    /// the virtual time it was written.
    fn step_until_cmd(&mut self, cmd: &str, max_ms: u64, step: u64) -> Option<u64> {
        let before = self.dev.count(cmd);
        let mut waited = 0;
        while waited < max_ms {
            self.advance(step);
            waited += step;
            if self.dev.count(cmd) > before {
                return Some(self.now);
            }
        }
        None
    }

    /// Advance like the production loop — bus inputs applied before every
    /// timer pass — until the next ON reaches the wire.
    fn wait_for_on(&mut self, max_ms: u64) -> Option<u64> {
        let before = self.dev.count(CMD_ON);
        let mut waited = 0;
        while waited < max_ms {
            self.advance(100);
            self.pump();
            waited += 100;
            if self.dev.count(CMD_ON) > before {
                return Some(self.now);
            }
        }
        None
    }
}

fn base_frame_rig() -> Rig {
    let mut r = rig(1_000, 1_800_000);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r
}

// ------------------------------------------------------------------- tests

/// Fault 33 (`FAULT_BMS_ZERO_DATA`) clears automatically when a valid frame
/// decodes.
#[test]
fn zero_data_fault_clears_on_the_next_decoded_frame() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(2_500);
    assert!(
        !r.fault_set_has("33"),
        "precondition: fault 33 raised before any zero frame"
    );

    r.dev
        .inject(&[vec![0u8; 16], vec![0u8; 16], vec![0u8; 16]], true);
    r.advance(1_500);
    assert!(r.fault_set_has("33"), "zero data must raise fault 33");
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "a critical fault reports the pack not present"
    );

    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.advance(2_500);
    assert!(
        !r.fault_set_has("33"),
        "fault 33 was not cleared by the next decoded frame"
    );
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("true"),
        "the pack is present again"
    );
}

/// Fault 6 (second-level over-temperature) is critical: activating it clears
/// stale measurements and publishes the pack as not present. Fault 6 sits
/// below 33, so criticality must use the explicit table rather than `f >= 33`.
#[test]
fn second_level_over_temp_fault_reports_the_pack_not_present() {
    let mut r = base_frame_rig();
    let mut faults = r.faults_subscriber();
    r.start();
    r.advance(2_500);
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("true"),
        "precondition: the pack is present and publishing"
    );

    // STATUS0 fault word bit 5 (0x20) is hardware fault 6.
    r.dev.inject(
        &blocks(58_000, -40, 90, S_ACTIVE, 0x20, [25, 25, 24, 24], false),
        true,
    );
    // Step in slices so the assertion lands on the poll that raises the fault,
    // before the next poll re-publishes the (unchanged) raw frame.
    let mut raised = false;
    for _ in 0..20 {
        r.advance(100);
        if r.fault_set_has("6") {
            raised = true;
            break;
        }
    }
    assert!(raised, "fault 6 must be added to battery:0:fault");

    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "fault 6 is critical: the pack must be reported not present"
    );
    for (field, want) in [
        ("voltage", "0"),
        ("charge", "0"),
        ("state", "unknown"),
        ("serial-number", ""),
        ("fault-code", "0"),
    ] {
        assert_eq!(
            r.field(StateKey::Battery0, field).as_deref(),
            Some(want),
            "{field} kept a stale value after the critical fault"
        );
    }

    let mut entry = None;
    for _ in 0..16 {
        match faults.next_notification().unwrap() {
            Notification::TopicEntry { topic, payload, .. } if topic == "events:faults" => {
                let payload = String::from_utf8_lossy(&payload).into_owned();
                if payload.contains("battery:0") {
                    entry = Some(payload);
                    break;
                }
            }
            _ => continue,
        }
    }
    let entry = entry.expect("no events:faults entry for fault 6");
    assert!(
        entry.starts_with('+') && entry.contains("\t6\t") && entry.contains("battery:0"),
        "events:faults entry={entry:?}, want a positive fault 6 for battery:0"
    );
}

/// The reader starts with stand-by/closed defaults when no vehicle hash exists
/// yet, entering fast wait-arrival discovery immediately rather than stalling
/// on a cold boot.
#[test]
fn reader_starts_against_defaults_when_vehicle_state_is_absent() {
    let mut r = rig(40_000, 1_800_000);
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.start();
    r.advance(100);
    assert!(
        r.dev.count("disc:100") > 0,
        "reader did not leave init on a cold boot, or left it with the absent-slot \
         period instead of fast wait-arrival discovery; log={:?}",
        r.dev.log
    );
}

/// The 30 s reader-error debounce (fault 35) must survive repeated failed
/// reinitialisation attempts without being reset on each retry.
#[test]
fn nfc_reader_fault_elapses_while_initialization_keeps_failing() {
    let mut r = rig(40_000, 1_800_000);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.dev.init_err = true;
    r.start();
    r.advance(40_000);
    assert!(
        r.fault_set_has("35"),
        "fault 35 never activated across the reinit loop; log={:?}",
        r.dev.log
    );
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "a critical reader fault reports the pack not present"
    );
}

/// A status frame that decodes without a state word must not confirm OFF from
/// cached state.
#[test]
fn off_confirmation_rejects_a_frame_without_a_state_word() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(3_000);
    assert!(r.dev.wrote(CMD_ON), "precondition: pack commanded ON");

    // The pack falls back to idle, then the seatbox opens: the fresh read that
    // must confirm OFF returns a status1 shorter than 16 bytes.
    r.dev.inject(&frame(58_000, 90, S_IDLE), true);
    r.advance(1_500);
    assert_eq!(
        r.field(StateKey::Battery0, "state").as_deref(),
        Some("idle")
    );

    r.push_vehicle("stand-by", "open");
    r.pump();
    let mut short1 = frame(58_000, 90, S_IDLE)[1].clone();
    short1.truncate(8);
    r.dev.blocks[1] = short1;
    r.advance(600);

    assert!(
        !r.dev.wrote(CMD_OPENED),
        "an undecodable state word confirmed OFF from the cached idle; log={:?}",
        r.dev.log
    );
    let state = r.svc.reader(0).state();
    assert!(
        matches!(state, St::SendOff | St::ReadOffStatus),
        "state={state:?}, want the OFF loop (not send_opened)"
    );

    // A complete idle frame is accepted and the loop advances.
    r.dev.inject(&frame(58_000, 90, S_IDLE), true);
    r.advance(2_000);
    assert!(
        r.dev.wrote(CMD_OPENED),
        "the open loop did not advance after a decodable frame; log={:?}",
        r.dev.log
    );
}

/// A BMS comms fault (34) that elapses outside the tag-present hierarchy is
/// not reported.
#[test]
fn comms_fault_activation_is_gated_on_tag_present() {
    let mut r = base_frame_rig();
    // Reads fail from the start; after the third failed status read (3 x the
    // 5-attempt read budget) initialize starts failing too, so the FSM can no
    // longer enter tag_present while the 5 s set debounce elapses.
    r.dev.read_err = Some(NfcError::Hal);
    r.dev.write_err = Some(NfcError::Hal);
    r.dev.init_err_after_reads = Some(10);
    r.start();
    r.advance(13_000);
    assert!(
        !r.fault_set_has("34"),
        "fault 34 was reported outside tag_present; log tail={:?}",
        &r.dev.log[r.dev.log.len().saturating_sub(12)..]
    );
}

/// A `TagDeparted` from `select_tag(0)` during an arbiter-busy retry terminates
/// the retry cleanly as a departure.
#[test]
fn select_tag_departure_ends_the_arbiter_retry() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(1_500);
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("true"),
        "precondition: pack present"
    );

    r.dev.read_err = Some(NfcError::ArbiterBusy);
    r.dev.select_err = Some(NfcError::TagDeparted);
    r.advance(1_500);
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "a tag departed during the arbiter retry did not end in a departure; log tail={:?}",
        &r.dev.log[r.dev.log.len().saturating_sub(12)..]
    );
}

/// Runtime changes to `scooter.dual-battery` take effect immediately.
#[test]
fn dual_battery_setting_is_reread_when_it_changes() {
    let mut r = rig(1_000, 1_800_000);
    r.push_vehicle("stand-by", "closed");
    r.push(StateKey::Battery0, "voltage", "58000");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.start();
    assert_eq!(r.svc.reader(1).role, Role::Inactive);

    r.push(StateKey::Settings, "scooter.dual-battery", "true");
    r.pump();
    assert_eq!(
        r.svc.reader(1).role,
        Role::Active,
        "the runtime dual-battery change was not applied"
    );
    assert!(
        r.svc.reader(1).enabled,
        "closed seatbox enables the active slot"
    );
}

/// Enabling dual-battery mode only enables slot 1 when seatbox state is known
/// to be closed; a missing seatbox key leaves it disabled.
#[test]
fn dual_battery_activation_without_seatbox_state_leaves_the_slot_disabled() {
    let mut r = rig(1_000, 1_800_000);
    r.push(StateKey::Battery0, "voltage", "58000");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.start();
    r.push(StateKey::Settings, "scooter.dual-battery", "true");
    r.pump();
    assert_eq!(r.svc.reader(1).role, Role::Active);
    assert!(
        !r.svc.reader(1).enabled,
        "a missing seatbox key must not enable the slot"
    );
}

/// The first open of an already-present, awake pack waits 2 s
/// (`T_CMD_FIRST_OPENED_AWAKE`) between `SeatboxOpened` and `InsertedInScooter`,
/// not the 400 ms insertion pace.
#[test]
fn first_seatbox_open_of_a_present_pack_uses_the_wake_up_pace() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(3_000);
    r.dev.inject(&frame(58_000, 90, S_IDLE), true);
    r.advance(1_500);

    r.push_vehicle("stand-by", "open");
    r.pump();
    let opened = r
        .step_until_cmd(CMD_OPENED, 2_000, 100)
        .expect("SEATBOX_OPENED was not written after the open");
    let inserted = r
        .step_until_cmd("cmd:44414e41", 4_000, 100)
        .expect("INSERTED_IN_SCOOTER was not written after the open");
    assert_eq!(
        inserted - opened,
        2_000,
        "OPENED→INSERTED gap (log={:?})",
        &r.dev.log[r.dev.log.len().saturating_sub(10)..]
    );
}

/// The service holds a suspend inhibitor during NFC discovery/transactions and
/// releases it on the command write path.
#[test]
fn suspend_inhibitor_is_held_and_released_around_nfc_work() {
    let mut r = base_frame_rig();
    r.start();
    assert!(
        r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "the reader did not take the suspend inhibitor on entering discovery"
    );

    // The first command write happens inside send_closed at ~600 ms and
    // releases the inhibitor again.
    r.advance(1_000);
    assert!(
        !r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "the inhibitor was not released on the write path"
    );
}

/// A transient stop-discovery failure is logged rather than treated as a
/// wedged reader.
#[test]
fn stop_discovery_transient_failure_does_not_reinitialise() {
    let mut r = base_frame_rig();
    r.dev.stop_err = Some(NfcError::Transient);
    r.start();
    assert!(
        r.stays_out_of_reinit(2_000, 100),
        "a transient stop-discovery error reinitialised the reader"
    );
    assert!(r.dev.count("stopdisc") > 0, "the stop path never ran");
    assert!(!r.fault_set_has("35"), "no reader fault may be raised");
}

/// A transient read error retries without reinitialising the reader.
#[test]
fn transient_read_error_retries_without_reinitialising() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(1_500);
    r.dev.read_err = Some(NfcError::Transient);
    assert!(
        r.stays_out_of_reinit(2_500, 100),
        "a transient read error reinitialised the reader"
    );
    assert!(!r.fault_set_has("35"), "no reader fault may be raised");
}

/// Multiple tags in the field are warned and retried without reinitialising
/// the reader.
#[test]
fn multiple_tags_does_not_reinitialise() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(1_500);
    r.dev.detect_err = Some(NfcError::MultipleTags);
    assert!(
        r.stays_out_of_reinit(2_500, 100),
        "multiple tags reinitialised the reader"
    );
    assert!(!r.fault_set_has("35"), "no reader fault may be raised");
}

/// Contrast pin: a HAL read error triggers reader reinitialisation.
#[test]
fn hal_read_error_reinitialises() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(1_500);
    r.dev.read_err = Some(NfcError::Hal);
    assert!(
        r.step_into_reinit(2_500, 100),
        "a HAL read error did not reinitialise the reader"
    );
}

/// A `start_discovery` failure triggers reader reinitialisation (`Ev::Reinit`).
#[test]
fn discovery_start_failure_reinitialises_the_reader() {
    let mut r = rig(40_000, 1_800_000);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r.dev.start_err = true;
    r.start();
    assert_eq!(
        r.svc.reader(0).state(),
        St::NfcReaderOff,
        "a failed StartDiscovery must trigger EvReinit (log={:?})",
        r.dev.log
    );
}

/// Graceful stop (`SIGINT`/`SIGTERM`): stops timers, releases suspend
/// inhibitors, and deinitialises the HAL while leaving the last published
/// `battery:N` bus state in place.
#[test]
fn sigterm_stop_releases_the_inhibitor_and_deinitialises_the_readers() {
    let mut r = base_frame_rig();
    r.start();
    assert!(
        r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "precondition: the reader holds the inhibitor before the stop"
    );
    let deinits = r.dev.count("deinit");

    r.svc.stop(&mut r.busconn, &mut r.dev);

    assert!(
        !r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "a graceful SIGTERM left the suspend inhibitor behind"
    );
    assert!(
        r.dev.count("deinit") > deinits,
        "Stop did not deinitialize the reader HAL (log={:?})",
        r.dev.log
    );
    assert!(
        r.field(StateKey::Battery0, "present").is_some(),
        "Stop must leave the last published bus state in place"
    );
}

/// A `power:inhibits` member has no TTL, so a crash between take and release
/// leaves it set; a restart reconciles stale per-reader entries on startup
/// before any reader can hold one again.
#[test]
fn a_crashed_inhibitor_member_is_reconciled_on_restart() {
    let mut r = base_frame_rig();
    r.start();
    assert!(
        r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "precondition: the reader holds the inhibitor before the crash"
    );

    // Crash: no `stop`, so the member is never released.
    r.svc = Service::with_readers(
        cfg(1_000, 1_800_000),
        vec![
            Reader::new(0, Role::Active, true, 0),
            Reader::new(1, Role::Inactive, true, 0),
        ],
    );
    for member in ["scootie-battery:0", "scootie-battery:1"] {
        assert!(
            r.client.set_has("power:inhibits", member).unwrap(),
            "the stale member {member} must survive the crash"
        );
    }

    // Restart with a failing reader. Each reader still takes and releases its
    // own member while passing through `WaitArrival`, so the final set is
    // empty whether or not startup reconciled; the first HAL `initialize` is
    // the observable instant: it follows the startup sweep and precedes the
    // reader's first take.
    r.dev.init_err = true;
    r.dev.init_views.clear();
    r.start();
    let (dev, members) = r
        .dev
        .init_views
        .first()
        .cloned()
        .expect("restart did not initialize the HAL");
    assert_eq!(dev, 0, "reader 1 initialized before reader 0");
    assert_eq!(
        members,
        Vec::<String>::new(),
        "startup did not clear the stale per-reader members before the first reader ran"
    );
}

/// Fault 32 is raised only when the service is *not* switching on a low-SOC or
/// already-faulted pack. An enabled pack below the SOC threshold that stays
/// idle is expected not to comply yet — no fault.
#[test]
fn fault_32_is_gated_while_switching_on_a_low_soc_pack() {
    let mut r = rig(1_000, 1_800_000);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(
        &blocks(58_000, -40, 5, S_IDLE, 0, [25, 25, 24, 24], true),
        true,
    );
    r.start();
    r.advance(9_000);
    assert!(
        !r.fault_set_has("32"),
        "fault 32 must stay gated while switching on a low-SOC pack"
    );
}

/// The keep-alive interval uses the configured beat in stand-by and the fast
/// 10 s beat everywhere else so a parked or riding pack cannot fall asleep
/// between commands.
#[test]
fn keep_alive_beat_follows_the_vehicle_state() {
    for (vehicle, want) in [("stand-by", 40_000u64), ("parked", 10_000)] {
        let mut r = rig(40_000, 1_800_000);
        r.svc.cfg.update_on_ms = 10_000;
        r.push_vehicle(vehicle, "closed");
        r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
        r.start();
        // The tag-freshness confirmation retries every 3 s for the first 9 s
        // after insertion; measure the steady-state beat after that window.
        r.advance(12_000);
        let first = r
            .wait_for_on(want + 10_000)
            .unwrap_or_else(|| panic!("no steady-state ON in {vehicle}"));
        let second = r
            .wait_for_on(want + 10_000)
            .unwrap_or_else(|| panic!("no second steady-state ON in {vehicle}"));
        let gap = second - first;
        assert!(
            gap.abs_diff(want) <= 1_500,
            "{vehicle} keep-alive was {gap} ms, want the {want} ms beat"
        );
    }
}

/// An all-zero block fails the whole status read and raises fault 33 rather
/// than decoding as `state=unknown` and falsely raising fault 32.
#[test]
fn a_partially_zero_frame_is_zero_data_not_a_frame() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(2_500);
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("true"),
        "precondition: the pack is present"
    );

    let mut f = frame(58_000, 90, S_ACTIVE);
    f[1] = vec![0u8; 16];
    r.dev.inject(&f, true);
    r.advance(2_500);
    assert!(
        r.fault_set_has("33"),
        "an all-zero STATUS1 must raise fault 33 (data unavailable)"
    );
    assert!(
        !r.fault_set_has("32"),
        "zero data must not be reported as a pack disobeying commands"
    );
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "a critical zero-data fault reports the pack not present"
    );
}

/// Simultaneous cell over- and under-voltage (faults 9 and 11) indicates a
/// broken signal wire (fault 5) and suppresses the redundant cell faults.
#[test]
fn simultaneous_cell_voltage_faults_report_the_broken_signal_wire() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(2_500);

    let code: u16 = (1 << 8) | (1 << 10); // faults 9 and 11
    r.dev.inject(
        &blocks(58_000, -40, 90, S_ACTIVE, code, [25, 25, 24, 24], false),
        true,
    );
    r.advance(2_500);
    assert!(
        r.fault_set_has("5"),
        "the signal-wire fault (5) was not derived from faults 9 + 11"
    );
    assert!(
        !r.fault_set_has("9") && !r.fault_set_has("11"),
        "the cell voltage pair must not be reported alongside the wire fault"
    );
}

/// A tag that is not a Type 2 Tag is not a battery pack and is handled as a
/// departure at discovery time rather than triggering a HAL reinit loop.
#[test]
fn a_foreign_tag_on_the_reader_is_not_a_pack() {
    let mut r = base_frame_rig();
    r.start();
    r.advance(2_500);
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("true"),
        "precondition: the pack is present"
    );

    r.dev.foreign = true;
    assert!(
        r.stays_out_of_reinit(4_000, 100),
        "a foreign tag must be a departure, not a reader reinitialise"
    );
    assert_eq!(
        r.field(StateKey::Battery0, "present").as_deref(),
        Some("false"),
        "the foreign tag must not be reported as the pack"
    );
}

/// Waking an `Asleep` pack with the seatbox closed schedules a single 3 s
/// follow-up `SeatboxClosed` heartbeat (giving the battery LED ring MCU time
/// to finish booting), then returns to the normal 40 s stand-by beat (or 30 min
/// beat on an inactive slot).
#[test]
fn waking_asleep_pack_closed_sends_one_shot_followup_seatbox_closed() {
    // Active slot: Asleep -> Active on first ON (which cancels `Tk::Confirm`),
    // yet a one-shot 3 s follow-up `SeatboxClosed` is still sent before the
    // 40 s stand-by beat takes over.
    let mut r = rig(40_000, 1_800_000);
    r.svc.readers.truncate(1);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ASLEEP), true);
    r.dev.activate_on_on = true;
    r.start();

    let first_closed = r
        .step_until_cmd(CMD_CLOSED, 2_000, 100)
        .expect("initial SeatboxClosed was not written");
    r.advance(1_000);
    assert_eq!(
        r.svc.reader(0).state(),
        St::WaitUpdate,
        "reader should settle in WaitUpdate after activation; log={:?}",
        r.dev.log
    );

    let followup_closed = r
        .step_until_cmd(CMD_CLOSED, 5_000, 100)
        .expect("3 s follow-up SeatboxClosed was not sent after waking an Asleep pack");
    assert!(
        followup_closed - first_closed <= 5_000,
        "follow-up SeatboxClosed arrived too late: {} ms",
        followup_closed - first_closed
    );

    r.advance(1_500);
    let closed_before = r.dev.count(CMD_CLOSED);
    r.advance(15_000);
    assert_eq!(
        r.dev.count(CMD_CLOSED),
        closed_before,
        "follow-up must be one-shot, not repeating every 3 s; log={:?}",
        r.dev.log
    );

    // Inactive slot (30 min off-update): an `Asleep` pack still gets one 3 s
    // follow-up `SeatboxClosed` and then settles onto the 30 min beat (no 3 s loop).
    let mut r_off = rig(40_000, 1_800_000);
    r_off.svc.readers.remove(0);
    r_off.push_vehicle("stand-by", "closed");
    r_off.dev.inject(&frame(58_000, 90, S_ASLEEP), true);
    r_off.start();

    let off_first = r_off
        .step_until_cmd(CMD_CLOSED, 2_000, 100)
        .expect("inactive slot did not send initial SeatboxClosed");
    // Pack wakes to Idle on the first command (canceling `Tk::Confirm`).
    r_off.dev.inject(&frame(58_000, 90, S_IDLE), true);
    r_off.advance(1_000);
    assert_eq!(r_off.svc.reader(0).state(), St::WaitUpdate);

    let off_followup = r_off
        .step_until_cmd(CMD_CLOSED, 5_000, 100)
        .expect("inactive slot did not send 3 s follow-up SeatboxClosed");
    assert!(
        off_followup - off_first <= 5_000,
        "inactive follow-up SeatboxClosed arrived too late: {} ms",
        off_followup - off_first
    );

    r_off.advance(1_500);
    let off_closed_before = r_off.dev.count(CMD_CLOSED);
    r_off.advance(60_000);
    assert_eq!(
        r_off.dev.count(CMD_CLOSED),
        off_closed_before,
        "inactive slot must return to 30 min beat after one-shot follow-up; log={:?}",
        r_off.dev.log
    );
}

/// A transient `SeatboxClosed` write failure is retried before entering
/// `WaitUpdate` (rather than sleeping 40 s or 30 min without delivering it),
/// and bounded retries still release the suspend inhibitor on persistent failure.
#[test]
fn failed_seatbox_closed_write_retries_before_wait_update() {
    let mut r = rig(40_000, 1_800_000);
    r.svc.readers.truncate(1);
    r.push_vehicle("stand-by", "closed");
    r.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    // `write_command` breaks immediately on `NfcError::Transient`, so failing
    // one `SeatboxClosed` write makes the first `SendClosed` return Err, and
    // the retry succeeds immediately.
    r.dev.fail_closed_writes = 1;
    r.start();

    let closed_at = r
        .step_until_cmd(CMD_CLOSED, 3_000, 100)
        .expect("SeatboxClosed was not retried after a transient write failure");
    assert!(
        closed_at < 3_000,
        "SeatboxClosed retry waited for heartbeat instead of retrying immediately: {closed_at} ms"
    );
    assert_eq!(
        r.dev.count("wfail:closed"),
        1,
        "precondition: first SendClosed did not fail; log={:?}",
        r.dev.log
    );
    r.advance(1_000);
    assert_eq!(r.svc.reader(0).state(), St::WaitUpdate);
    assert!(
        !r.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "inhibitor must be released once SendClosed succeeds"
    );

    // Persistent failure must be bounded so the suspend inhibitor is released.
    let mut r2 = rig(40_000, 1_800_000);
    r2.svc.readers.truncate(1);
    r2.push_vehicle("stand-by", "closed");
    r2.dev.inject(&frame(58_000, 90, S_ACTIVE), true);
    r2.dev.fail_closed_writes = 100;
    r2.start();
    r2.advance(5_000);
    assert_eq!(
        r2.svc.reader(0).state(),
        St::WaitUpdate,
        "persistent SendClosed failure must still reach WaitUpdate; log={:?}",
        r2.dev.log
    );
    assert!(
        !r2.client
            .set_has("power:inhibits", "scootie-battery:0")
            .unwrap(),
        "persistent SendClosed failure must not wedge the suspend inhibitor"
    );
}
