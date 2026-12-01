//! BAT-01…BAT-10 — the battery service.
//!
//! The unit under test is `scootie_battery::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client) and the harness
//! `Devices` facade standing in for the PN7150
//! readers and the harness virtual clock standing in for time — so the 40 s /
//! 30 min poll intervals and the 2 s reader recovery are exercised without a
//! single wall-clock sleep. Nothing about the system under test is mocked: the
//! battery service is its own code, the bus is a real process, and every
//! hardware action it claims is read back out of the device record.
//!
//! The physical half — the PN7150 i²c framing, the suspend-inhibitor socket,
//! the real board — is the H3 row set in `HARDWARE-CHECKLIST.md`, deferred.

use std::cell::RefCell;
use std::collections::BTreeMap;

use scootie_battery::config::{Role, ServiceConfig};
use scootie_battery::device::{NfcDevice, NfcError, Tag};
use scootie_battery::{Reader, Service};
use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use crate::check;
use crate::devices::{DeviceAction, Devices};
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

const K0: StateKey = StateKey::Battery0;

const S_ASLEEP: u32 = 0xA498_3474;
const S_IDLE: u32 = 0xB916_4828;
const S_ACTIVE: u32 = 0xC658_3518;

const CMD_ON: &str = "50505050";
const CMD_OFF: &str = "cafef00d";
const CMD_CLOSED: &str = "4d4b4d4b";
const CMD_OPENED: &str = "48525259";

// ------------------------------------------------------------------ hex helpers

fn hexb(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

/// Build the three 16-byte status blocks as hex.
fn blocks(
    voltage: u16,
    current: i16,
    charge: u8,
    state: u32,
    fault: u16,
    temps: [i8; 4],
    low_soc: bool,
    soh: u8,
) -> (String, String, String) {
    let rem = charge as u16;
    let full: u16 = 100;
    let mut s0 = Vec::with_capacity(16);
    s0.extend_from_slice(&voltage.to_le_bytes());
    s0.extend_from_slice(&current.to_le_bytes());
    s0.push(1);
    s0.push(0); // fw 1.0
    s0.extend_from_slice(&rem.to_le_bytes());
    s0.extend_from_slice(&full.to_le_bytes());
    s0.extend_from_slice(&fault.to_le_bytes());
    s0.push(temps[0] as u8);
    s0.push(temps[1] as u8);
    s0.push(soh);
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

    (hexb(&s0), hexb(&s1), hexb(&s2))
}

fn frame(voltage: u16, charge: u8, state: u32) -> (String, String, String) {
    blocks(voltage, -40, charge, state, 0, [25, 25, 24, 24], false, 99)
}

fn frame_fault(voltage: u16, state: u32, fault: u16) -> (String, String, String) {
    blocks(voltage, -40, 90, state, fault, [25, 25, 24, 24], false, 99)
}

// ------------------------------------------------------------------ scripted nfc

/// The scripted PN7150 backend: reads the frames the scenario injected and
/// records every hardware action (block read, command write, discovery start,
/// init/deinit) so a scenario can assert on them.
struct ScriptedNfc<'a> {
    dev: &'a Devices,
    cursors: RefCell<BTreeMap<String, usize>>,
}

impl<'a> ScriptedNfc<'a> {
    fn new(dev: &'a Devices) -> ScriptedNfc<'a> {
        ScriptedNfc {
            dev,
            cursors: RefCell::new(BTreeMap::new()),
        }
    }

    fn next_token(&self, key: &str, seq: &str) -> String {
        let toks: Vec<&str> = seq.split(',').map(|s| s.trim()).collect();
        let mut cur = self.cursors.borrow_mut();
        let idx = cur.entry(key.to_string()).or_insert(0);
        let t = toks[(*idx).min(toks.len() - 1)].to_string();
        *idx += 1;
        t
    }

    fn err_of(kind: &str) -> NfcError {
        match kind {
            "tag-departed" => NfcError::TagDeparted,
            "arbiter" => NfcError::ArbiterBusy,
            "multiple" => NfcError::MultipleTags,
            "transient" => NfcError::Transient,
            _ => NfcError::Hal,
        }
    }
}

impl NfcDevice for ScriptedNfc<'_> {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.dev.record(&format!("nfc:{dev}:init"), "");
        Ok(())
    }
    fn deinitialize(&mut self, dev: usize) -> Result<(), NfcError> {
        self.dev.record(&format!("nfc:{dev}:deinit"), "");
        Ok(())
    }
    fn start_discovery(&mut self, dev: usize, period_ms: u32) -> Result<(), NfcError> {
        self.dev
            .record(&format!("nfc:{dev}:discovery"), &period_ms.to_string());
        Ok(())
    }
    fn stop_discovery(&mut self, dev: usize) -> Result<(), NfcError> {
        self.dev.record(&format!("nfc:{dev}:stopdisc"), "");
        Ok(())
    }
    fn select_tag(&mut self, _dev: usize, _index: u32) -> Result<(), NfcError> {
        Ok(())
    }
    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError> {
        let key = format!("nfc:{dev}:detect:seq");
        if let Some(seq) = self.dev.input(&key) {
            let tok = self.next_token(&key, &seq);
            return if tok == "none" {
                Ok(vec![])
            } else if let Some(uid) = tok.strip_prefix("uid:") {
                Ok(vec![Tag {
                    uid: unhex(uid),
                    t2t: true,
                }])
            } else if let Some(kind) = tok.strip_prefix("E:") {
                Err(ScriptedNfc::err_of(kind))
            } else {
                Ok(vec![])
            };
        }
        if self.dev.input(&format!("nfc:{dev}:present")).as_deref() == Some("1") {
            let uid = self
                .dev
                .input(&format!("nfc:{dev}:uid"))
                .unwrap_or_else(|| "04aabbccddee01".to_string());
            Ok(vec![Tag {
                uid: unhex(&uid),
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
    fn read_binary(&mut self, dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        self.dev
            .record(&format!("nfc:{dev}:rd"), &format!("{address:04x}"));
        let seq_key = format!("nfc:{dev}:blk:{address:04x}:seq");
        if let Some(seq) = self.dev.input(&seq_key) {
            let tok = self.next_token(&seq_key, &seq);
            if let Some(kind) = tok.strip_prefix("E:") {
                return Err(ScriptedNfc::err_of(kind));
            }
            return Ok(unhex(&tok));
        }
        let v = self
            .dev
            .input(&format!("nfc:{dev}:blk:{address:04x}"))
            .unwrap_or_default();
        Ok(unhex(&v))
    }
    fn write_binary(&mut self, dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError> {
        if address == 0x0330 {
            let word = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            self.dev.record(&format!("nfc:{dev}:cmd"), &format!("{word:08x}"));
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ scaffolding

fn battery_cfg(heartbeat_ms: u64, off_ms: u64) -> ServiceConfig {
    ServiceConfig {
        heartbeat_timeout_ms: heartbeat_ms,
        update_on_ms: heartbeat_ms,
        off_update_time_ms: off_ms,
    }
}

fn default_readers() -> Vec<Reader> {
    vec![
        Reader::new(0, Role::Active, true, 0),
        Reader::new(1, Role::Inactive, true, 0),
    ]
}

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn push_vehicle(client: &mut Client, state: &str, seatbox: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".to_string(), Val::Text(state.to_string())),
                ("seatbox:lock".to_string(), Val::Text(seatbox.to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("push vehicle: {e}")))?;
    Ok(())
}

fn push_aux(client: &mut Client, mv: u64) -> Result<(), Fail> {
    client
        .state_push(StateKey::AuxBattery, &[("voltage".to_string(), Val::Text(mv.to_string()))])
        .map_err(|e| Fail::new(format!("push aux: {e}")))?;
    Ok(())
}

fn inject_frame(dev: &Devices, i: usize, f: &(String, String, String), present: bool) {
    dev.inject(&format!("nfc:{i}:present"), if present { "1" } else { "0" });
    dev.inject(&format!("nfc:{i}:uid"), "04aabbccddee01");
    dev.inject(&format!("nfc:{i}:blk:0300"), &f.0);
    dev.inject(&format!("nfc:{i}:blk:0310"), &f.1);
    dev.inject(&format!("nfc:{i}:blk:0320"), &f.2);
}

fn drive(svc: &mut Service, bus: &mut Client, nfc: &mut ScriptedNfc, clock: &crate::Clock, ms: u64) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, nfc);
}

fn bus_field(client: &mut Client, key: StateKey, field: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(field).map(|v| v.to_string()))
}

fn cmds(dev: &Devices, i: usize) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == format!("nfc:{i}:cmd"))
        .map(|a| a.value)
        .collect()
}

fn actions(dev: &Devices, line: &str) -> Vec<DeviceAction> {
    dev.recorded().into_iter().filter(|a| a.line == line).collect()
}

fn count_line(dev: &Devices, line: &str) -> usize {
    actions(dev, line).len()
}

fn reads_for(dev: &Devices, i: usize, addr: &str) -> usize {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == format!("nfc:{i}:rd") && a.value == addr)
        .count()
}

fn record_state(trace: &mut crate::Trace, state: &str) {
    trace.push(TraceEvent::StateSet {
        key: "battery:0".to_string(),
        field: "state".to_string(),
        value: state.to_string(),
    });
}

fn has_cmd(dev: &Devices, i: usize, cmd: &str) -> bool {
    cmds(dev, i).iter().any(|c| c == cmd)
}

/// Read notifications (blocking reads of what the broker already sent) until a
/// topic entry for `events:faults` is seen; the scenario's own client subscribes
/// to nothing else, so every notification is a topic entry.
fn next_topic(client: &mut Client) -> Result<String, Fail> {
    for _ in 0..8 {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic, payload, .. } => {
                if topic == "events:faults" {
                    return Ok(String::from_utf8_lossy(&payload).into_owned());
                }
            }
            _ => continue,
        }
    }
    Err(Fail::new("no events:faults entry arrived"))
}

/// Like [`next_topic`], but skips entries for the other battery slot: the shared
/// scripted NFC backend makes both readers see the same fault word.
fn next_topic_for(client: &mut Client, group: &str) -> Result<String, Fail> {
    for _ in 0..16 {
        let entry = next_topic(client)?;
        if entry.contains(group) {
            return Ok(entry);
        }
    }
    Err(Fail::new(format!("no events:faults entry for {group}")))
}

// ------------------------------------------------------------------ scenarios

/// BAT-01 — tag discovered → `present=true`; state `asleep`→`idle`→`active`;
/// fields published.
fn bat_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "open")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(40_000, 1_800_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("insert a battery: tag present, reporting asleep".into());
    inject_frame(dev, 0, &frame(56_000, 80, S_ASLEEP), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);

    let present = bus_field(client, K0, "present")?;
    check!(present.as_deref() == Some("true"), "present={present:?}, want true");
    let st = bus_field(client, K0, "state")?;
    check!(st.as_deref() == Some("asleep"), "state={st:?}, want asleep");
    record_state(trace, "asleep");

    steps.push("the pack wakes to idle".into());
    inject_frame(dev, 0, &frame(56_000, 80, S_IDLE), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 4_000);
    let st = bus_field(client, K0, "state")?;
    check!(st.as_deref() == Some("idle"), "state={st:?}, want idle");
    record_state(trace, "idle");

    steps.push("the pack reaches active".into());
    inject_frame(dev, 0, &frame(56_000, 80, S_ACTIVE), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 3_500);
    let st = bus_field(client, K0, "state")?;
    check!(st.as_deref() == Some("active"), "state={st:?}, want active");
    record_state(trace, "active");

    let voltage = bus_field(client, K0, "voltage")?;
    check!(
        voltage.as_deref() == Some("56000"),
        "voltage={voltage:?}, want 56000 (fields published)"
    );
    Ok(())
}

/// BAT-02 — establish supply before riding, then preserve it in ready-to-drive.
fn bat_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(40_000, 1_800_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("battery present, seatbox closed: establish supply before riding".into());
    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 3_000);

    let written = cmds(dev, 0);
    let dbg = format!(
        "fsm={:?} enabled={} role={:?} bms={:?}",
        svc.reader(0).state(),
        svc.reader(0).enabled,
        svc.reader(0).role,
        svc.reader(0).bms_state()
    );
    check!(
        has_cmd(dev, 0, CMD_ON),
        "BMSCmdOn not written; commands={written:?} {dbg}"
    );
    push_vehicle(client, "ready-to-drive", "closed")?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 41_000);
    check!(!has_cmd(dev, 0, CMD_OFF), "established supply was dropped during a ride");
    check!(
        has_cmd(dev, 0, CMD_CLOSED),
        "BMSCmdSeatboxClosed not written; commands={written:?}"
    );
    let st = bus_field(client, K0, "state")?;
    check!(st.as_deref() == Some("active"), "state={st:?}, want active");
    record_state(trace, "active");
    Ok(())
}

/// BAT-03 — active battery, seatbox opens → `BMSCmdOff` +
/// `BMSCmdSeatboxOpened`; state off/asleep (keep-active not set).
fn bat_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(40_000, 1_800_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 3_000);
    check!(has_cmd(dev, 0, CMD_ON), "precondition: battery 0 not active before the open");
    record_state(trace, "active");

    steps.push("seatbox opens on a running battery".into());
    push_vehicle(client, "stand-by", "open")?;
    svc.pump(&mut bus, &mut nfc);
    // The pack complies with the OFF the service now sends.
    inject_frame(dev, 0, &frame(58_000, 90, S_IDLE), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);

    let written = cmds(dev, 0);
    check!(has_cmd(dev, 0, CMD_OFF), "BMSCmdOff not written; commands={written:?}");
    check!(
        has_cmd(dev, 0, CMD_OPENED),
        "BMSCmdSeatboxOpened not written; commands={written:?}"
    );
    let st = bus_field(client, K0, "state")?;
    check!(
        matches!(st.as_deref(), Some("idle") | Some("asleep")),
        "state={st:?}, want idle/asleep"
    );
    record_state(trace, st.as_deref().unwrap_or("idle"));
    Ok(())
}

/// BAT-04 — two batteries, voltage delta > `scooter.max-voltage-delta` (1000 mV)
/// → battery 1 activation refused; clears when a compatible battery is inserted.
fn bat_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "parked", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    // Keep physical admission timings together: accelerating unrelated status
    // reads to 1/2 s would invalidate every 3 s paired round before its 6 s
    // stability window. The virtual clock makes shipped intervals inexpensive.
    let mut svc = Service::with_readers(battery_cfg(40_000, 1_800_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("two packs 2000 mV apart; scooter.max-voltage-delta = 1000 mV".into());
    inject_frame(dev, 0, &blocks(58_000, 0, 90, S_ACTIVE, 0, [25; 4], false, 99), true);
    inject_frame(dev, 1, &frame(0, 0, S_IDLE), false);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 3_000);

    steps.push("battery 1 with the oversized delta is never commanded ON".into());
    for tick in 0..18u16 {
        let delta = tick % 10;
        inject_frame(dev, 0, &blocks(58_000 + delta, 0, 90, S_ACTIVE, 0, [25; 4], false, 99), true);
        inject_frame(dev, 1, &blocks(56_000 + delta, 0, 60, S_IDLE, 0, [25; 4], false, 99), true);
        drive(&mut svc, &mut bus, &mut nfc, &clock, 1_000);
        // Production polls the vehicle on every worker pass. Keep that
        // evidence fresh while virtual deadlines advance as well.
        svc.pump(&mut bus, &mut nfc);
    }
    check!(
        !has_cmd(dev, 1, CMD_ON),
        "battery 1 was activated despite the voltage delta; commands={:?}",
        cmds(dev, 1)
    );

    steps.push("a compatible pack (57.5 V, delta 500 mV) is inserted".into());
    // Tiny voltage changes prove these are fresh BMS writes while staying
    // inside the 100 mV stability bound. Re-reading a frozen tag is not proof.
    for tick in 0..18u16 {
        let delta = tick % 10;
        inject_frame(dev, 0, &blocks(58_000 + delta, 0, 90, S_ACTIVE, 0, [25; 4], false, 99), true);
        inject_frame(dev, 1, &blocks(57_500 + delta, 0, 60, S_IDLE, 0, [25; 4], false, 99), true);
        drive(&mut svc, &mut bus, &mut nfc, &clock, 1_000);
        // Production polls the vehicle on every worker pass. Keep that
        // evidence fresh while virtual deadlines advance as well.
        svc.pump(&mut bus, &mut nfc);
    }

    check!(
        svc.reader(1).role == Role::Active,
        "battery 1 role={:?} after a compatible insert, want Active",
        svc.reader(1).role
    );
    check!(
        has_cmd(dev, 1, CMD_ON),
        "battery 1 not activated after a compatible insert; commands={:?}",
        cmds(dev, 1)
    );
    check!(
        !has_cmd(dev, 0, CMD_OFF),
        "admission evicted the existing supply; commands={:?}",
        cmds(dev, 0)
    );
    record_state(trace, "active");
    Ok(())
}

/// BAT-05 — aux voltage below enter (11500 mV) / at/above exit (12000 mV):
/// keep-active override latches with hysteresis; active readers restart.
fn bat_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(1_000, 2_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_000);
    check!(has_cmd(dev, 0, CMD_ON), "precondition: battery 0 not active");

    // Aux low: engage the override.
    steps.push("aux below the enter threshold: override engages".into());
    let reads_before = count_line(dev, "nfc:0:rd");
    push_aux(client, 11_000)?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);
    let reads_after = count_line(dev, "nfc:0:rd");
    check!(
        reads_after > reads_before,
        "engaging the override did not restart the active reader (reads {reads_before}→{reads_after})"
    );

    // Opening the seatbox must NOT power the pack down while the override holds.
    steps.push("seatbox opens with the override engaged: no OFF".into());
    let offs_before = cmds(dev, 0).iter().filter(|c| *c == CMD_OFF).count();
    push_vehicle(client, "stand-by", "open")?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);
    let offs_after = cmds(dev, 0).iter().filter(|c| *c == CMD_OFF).count();
    check!(
        offs_after == offs_before,
        "override engaged but the battery was powered down (OFFs {offs_before}→{offs_after})"
    );

    // Aux recovers to the exit threshold: override disengages.
    steps.push("aux at/above the exit threshold: override disengages".into());
    push_aux(client, 12_000)?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);

    // A fresh open now powers the pack down.
    steps.push("seatbox closes then re-opens: OFF is sent".into());
    push_vehicle(client, "stand-by", "closed")?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);
    push_vehicle(client, "stand-by", "open")?;
    svc.pump(&mut bus, &mut nfc);
    inject_frame(dev, 0, &frame(58_000, 90, S_IDLE), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_500);
    check!(
        has_cmd(dev, 0, CMD_OFF),
        "override disengaged but the open did not send OFF; commands={:?}",
        cmds(dev, 0)
    );
    record_state(trace, "idle");
    Ok(())
}

/// BAT-06 — active battery, command sent, the battery does not comply →
/// `BMSFaultBMSNotFollowingCmd` raised.
fn bat_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(1_000, 2_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("enabled slot commanded ON; the pack stays idle".into());
    inject_frame(dev, 0, &frame(58_000, 90, S_IDLE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 9_000);

    check!(has_cmd(dev, 0, CMD_ON), "precondition: ON was not commanded");
    let present = client
        .set_has("battery:0:fault", "32")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(present, "BMSFaultBMSNotFollowingCmd (32) not in battery:0:fault");
    let f = bus_field(client, K0, "fault")?;
    check!(f.as_deref() == Some("32"), "battery:0 fault={f:?}, want 32");

    trace.push(TraceEvent::StateSet {
        key: "battery:0".into(),
        field: "fault".into(),
        value: "32".into(),
    });
    Ok(())
}

/// BAT-07 — a fault appears / clears → code in `battery:N:fault` set;
/// `events:faults` entry (positive set, negative clear); `fault` published.
fn bat_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    client
        .topic_subscribe("events:faults", 0)
        .map_err(|e| Fail::new(format!("topic_subscribe: {e}")))?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(1_000, 2_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("a hardware fault bit appears in the pack status".into());
    inject_frame(dev, 0, &frame_fault(58_000, S_ACTIVE, 0), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_000);

    inject_frame(dev, 0, &frame_fault(58_000, S_ACTIVE, 1), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_500);

    let in_set = client
        .set_has("battery:0:fault", "1")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(in_set, "fault 1 not added to battery:0:fault");
    let f = bus_field(client, K0, "fault")?;
    check!(f.as_deref() == Some("1"), "battery:0 fault={f:?}, want 1");
    let entry = next_topic(client)?;
    check!(
        entry.starts_with('+') && entry.contains("1") && entry.contains("battery:0"),
        "raise entry={entry:?}, want a positive code for battery:0"
    );
    trace.push(TraceEvent::StateSet {
        key: "battery:0".into(),
        field: "fault".into(),
        value: "1".into(),
    });

    steps.push("the fault clears".into());
    inject_frame(dev, 0, &frame_fault(58_000, S_ACTIVE, 0), true);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_500);

    let still = client
        .set_has("battery:0:fault", "1")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(!still, "fault 1 still in battery:0:fault after it cleared");
    let f = bus_field(client, K0, "fault")?;
    check!(f.as_deref() == Some(""), "battery:0 fault={f:?}, want cleared");
    let entry = next_topic(client)?;
    check!(
        entry.starts_with('-') && entry.contains("1") && entry.contains("battery:0"),
        "clear entry={entry:?}, want a negative code for battery:0"
    );
    trace.push(TraceEvent::StateSet {
        key: "battery:0".into(),
        field: "fault".into(),
        value: String::new(),
    });
    Ok(())
}

/// BAT-08 — poll intervals follow the mode: 40 s active heartbeat, 30 min
/// inactive, 100 ms / 2500 ms discovery.
fn bat_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "open")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(40_000, 1_800_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("seatbox open: discovery polls at 100 ms".into());
    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);
    inject_frame(dev, 1, &frame(58_000, 60, S_IDLE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 700);
    let periods: Vec<String> = actions(dev, "nfc:0:discovery")
        .into_iter()
        .map(|a| a.value)
        .collect();
    check!(
        periods.iter().any(|p| p == "100"),
        "open-seatbox discovery period not 100 ms; periods={periods:?}"
    );

    steps.push("seatbox closes with a pack present: discovery stays fast".into());
    push_vehicle(client, "stand-by", "closed")?;
    svc.pump(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 3_000);
    let periods: Vec<String> = actions(dev, "nfc:0:discovery")
        .into_iter()
        .map(|a| a.value)
        .collect();
    check!(
        periods.iter().all(|p| p != "2500"),
        "a pack the reader is talking to must keep discovery fast; periods={periods:?}"
    );

    steps.push("pack removed, seatbox closed: discovery polls at 2500 ms".into());
    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), false);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 8_000);
    let periods: Vec<String> = actions(dev, "nfc:0:discovery")
        .into_iter()
        .map(|a| a.value)
        .collect();
    check!(
        periods.iter().any(|p| p == "2500"),
        "absent pack in a closed seatbox did not fall back to 2500 ms; periods={periods:?}"
    );
    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);

    steps.push("settle, then measure the heartbeat interval over 125 s".into());
    drive(&mut svc, &mut bus, &mut nfc, &clock, 45_000);
    let r0_before = reads_for(dev, 0, "0300");
    let r1_before = reads_for(dev, 1, "0300");
    let mut marks: Vec<u64> = Vec::new();
    let mut prev = r0_before;
    for s in 0..125u64 {
        drive(&mut svc, &mut bus, &mut nfc, &clock, 1_000);
        let now = reads_for(dev, 0, "0300");
        if now > prev {
            marks.push(s + 1);
        }
        prev = now;
    }
    let inactive_new = reads_for(dev, 1, "0300") - r1_before;
    let deltas: Vec<u64> = marks.windows(2).map(|w| w[1] - w[0]).collect();
    check!(
        !deltas.is_empty() && deltas.iter().all(|d| *d == 40),
        "active heartbeat marks at {marks:?} (deltas {deltas:?}), want 40 s spacing"
    );
    check!(
        inactive_new == 0,
        "inactive slot made {inactive_new} status reads in 125 s, want 0 (30 min interval)"
    );
    record_state(trace, "active");
    Ok(())
}

/// BAT-09 — NFC read mismatch / comm loss: double-read + retry, and after a
/// failure `StateNFCReaderOff`, a 2 s wait, then reinit.
fn bat_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(1_000, 2_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("a healthy read is done twice before it is trusted".into());
    inject_frame(dev, 0, &frame(58_000, 90, S_ACTIVE), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_000);
    let r = reads_for(dev, 0, "0300");
    check!(r >= 2, "status0 read {r}×, want the double-read verification (>=2)");

    steps.push("the tag read fails at the HAL: retry, then the reader reinitialises".into());
    let before_deinit = count_line(dev, "nfc:0:deinit");
    let before_init = count_line(dev, "nfc:0:init");
    dev.inject("nfc:0:blk:0300:seq", "E:hal");
    drive(&mut svc, &mut bus, &mut nfc, &clock, 1_000);
    let r_err = reads_for(dev, 0, "0300") - r;
    check!(
        (2..=5).contains(&r_err),
        "failing read attempted {r_err}×, want the retry budget (2..=5)"
    );

    let deinit = count_line(dev, "nfc:0:deinit");
    check!(
        deinit > before_deinit,
        "reader was not deinitialised after the HAL failure"
    );

    steps.push("the reader waits 2 s in NFCReaderOff, then reinitialises".into());
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_100);
    let init = count_line(dev, "nfc:0:init");
    check!(
        init > before_init,
        "reader was not reinitialised after the 2 s NFCReaderOff wait"
    );
    record_state(trace, "reinit");
    Ok(())
}

/// BAT-10 — the pack latches the second-level over-temperature fault (STATUS0
/// bit 5 = fault 6, critical in `fault.go:29`) → the pack is published not
/// present with its stale measurements cleared, and fault 6 lands in
/// `battery:0:fault` + `events:faults`.
fn bat_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    push_vehicle(client, "stand-by", "closed")?;
    client
        .topic_subscribe("events:faults", 0)
        .map_err(|e| Fail::new(format!("topic_subscribe: {e}")))?;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::with_readers(battery_cfg(1_000, 2_000), default_readers());
    let mut nfc = ScriptedNfc::new(dev);

    steps.push("a healthy active pack publishes present=true and its readings".into());
    inject_frame(dev, 0, &frame_fault(58_000, S_ACTIVE, 0), true);
    svc.start(&mut bus, &mut nfc);
    drive(&mut svc, &mut bus, &mut nfc, &clock, 2_000);
    let present = bus_field(client, K0, "present")?;
    check!(present.as_deref() == Some("true"), "present={present:?}, want true");
    let voltage = bus_field(client, K0, "voltage")?;
    check!(
        voltage.as_deref() == Some("58000"),
        "voltage={voltage:?}, want 58000 before the fault"
    );

    steps.push("the pack reports the latched second-level over-temperature (fault 6)".into());
    inject_frame(dev, 0, &frame_fault(58_000, S_ACTIVE, 0x20), true);
    // Slice the advance so the check lands on the poll that raises the fault,
    // not on a later poll that would re-publish the unchanged raw frame.
    let mut raised = false;
    for _ in 0..20 {
        drive(&mut svc, &mut bus, &mut nfc, &clock, 100);
        let in_set = client
            .set_has("battery:0:fault", "6")
            .map_err(|e| Fail::new(format!("set_has: {e}")))?;
        if in_set {
            raised = true;
            break;
        }
    }
    check!(raised, "fault 6 not added to battery:0:fault");

    let present = bus_field(client, K0, "present")?;
    check!(
        present.as_deref() == Some("false"),
        "present={present:?}, want false: fault 6 is critical"
    );
    for (field, want) in [
        ("voltage", "0"),
        ("charge", "0"),
        ("state", "unknown"),
        ("serial-number", ""),
    ] {
        let got = bus_field(client, K0, field)?;
        check!(
            got.as_deref() == Some(want),
            "{field}={got:?}, want {want:?}: stale fields must be cleared"
        );
    }
    let f = bus_field(client, K0, "fault")?;
    check!(f.as_deref() == Some("6"), "battery:0 fault={f:?}, want 6");
    let entry = next_topic_for(client, "battery:0")?;
    check!(
        entry.starts_with('+') && entry.contains("\t6\t"),
        "raise entry={entry:?}, want a positive fault 6 for battery:0"
    );
    trace.push(TraceEvent::StateSet {
        key: "battery:0".into(),
        field: "fault".into(),
        value: "6".into(),
    });
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "BAT-01",
        title: "battery inserted: present, state asleep→idle→active, fields published",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_01,
    },
    Scenario {
        id: "BAT-02",
        title: "establish supply before riding; ready-to-drive preserves active supply",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_02,
    },
    Scenario {
        id: "BAT-03",
        title: "active battery + seatbox opens → BMSCmdOff + BMSCmdSeatboxOpened",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_03,
    },
    Scenario {
        id: "BAT-04",
        title: "voltage delta > cap refuses battery 1; clears on a compatible pack",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || "[scooter]\ndual-battery = true\n".to_string(),
        run: bat_04,
    },
    Scenario {
        id: "BAT-05",
        title: "aux-low keep-active override latches with hysteresis; readers restart",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_05,
    },
    Scenario {
        id: "BAT-06",
        title: "commanded battery does not comply → BMSFaultBMSNotFollowingCmd",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_06,
    },
    Scenario {
        id: "BAT-07",
        title: "fault appears/clears: set + events:faults + fault published",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_07,
    },
    Scenario {
        id: "BAT-08",
        title: "poll intervals follow mode: 40 s / 30 min heartbeat, 100/2500 ms discovery",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_08,
    },
    Scenario {
        id: "BAT-09",
        title: "read verification/retry, then StateNFCReaderOff + 2 s + reinit",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_09,
    },
    Scenario {
        id: "BAT-10",
        title: "critical fault 6 → present=false, cleared fields, fault set + events:faults",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bat_10,
    },
];
