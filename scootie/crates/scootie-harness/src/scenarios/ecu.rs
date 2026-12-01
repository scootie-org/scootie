//! ECU-01…ECU-08 — the ECU service.
//!
//! The unit under test is `scootie_ecu::Service`, driven in-process against the
//! real `scootie-broker` process (with its own bus client) and the harness
//! `Devices` facade standing in for the CAN
//! controller and the harness virtual clock standing in for time — so the KERS
//! engine-on delay, the fault debounce and the 1 Hz link sample are exercised
//! without a single wall-clock sleep. Nothing about the system under test is
//! mocked: the ECU service is its own code, the bus is a real process, and every
//! control frame it claims is read back out of the device record.
//!
//! The physical half — socketcan on `can0`, the rtnetlink link counters, the real
//! controller — is the H3 row set in `HARDWARE-CHECKLIST.md`, deferred.

use std::cell::Cell;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use scootie_ecu::can::{
    BerrCounter, CanDevice, DeviceStats, Frame, LinkCounters, LinkLevel, LinkSample, LinkState,
};
use scootie_ecu::odometer::{FileStore, Store};
use scootie_ecu::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

const FAULT_SET: &str = "engine-ecu:fault";
const FAULT_TOPIC: &str = "events:faults";

// ------------------------------------------------------------------ hex helpers

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

// ------------------------------------------------------------------ frames

/// `ID:HEXDATA` as the scripted device reads it.
fn frame_token(id: u32, bytes: &[u8]) -> String {
    format!("{id:03X}:{}", hex(bytes))
}

fn f_status1(voltage_raw: u16, current_raw: i16, rpm: u16, raw_speed: u8, throttle: bool, brake: bool) -> String {
    let mut d = Vec::with_capacity(8);
    d.extend_from_slice(&voltage_raw.to_be_bytes());
    d.extend_from_slice(&(current_raw as u16).to_be_bytes());
    d.extend_from_slice(&rpm.to_be_bytes());
    d.push(raw_speed);
    d.push((throttle as u8) | ((brake as u8) << 1));
    frame_token(0x7E0, &d)
}

fn f_status2(temp: i8, code: u32) -> String {
    let mut d = vec![temp as u8, 0];
    d.extend_from_slice(&code.to_be_bytes());
    frame_token(0x7E1, &d)
}

fn f_status3(raw: u32) -> String {
    frame_token(0x7E2, &raw.to_be_bytes())
}

fn f_status4(bits: u8) -> String {
    frame_token(0x7E3, &[bits])
}

// ------------------------------------------------------------------ scripting

/// Append tokens to the scripted RX stream. `Devices` holds one value per line,
/// so the scenario grows the line and the device cursor only moves forward.
fn push_rx(dev: &Devices, tokens: &[String]) {
    append(dev, "can:rx", tokens);
}

/// Append states to the scripted link sample stream (`ERROR-ACTIVE`, `BUS-OFF`,
/// … or `E:err` for a failed read).
fn push_link(dev: &Devices, tokens: &[&str]) {
    append(dev, "can:link:state", &tokens.iter().map(|s| s.to_string()).collect::<Vec<_>>());
}

fn append(dev: &Devices, line: &str, tokens: &[String]) {
    let joined = tokens.join(",");
    let cur = dev.input(line).unwrap_or_default();
    let merged = if cur.is_empty() { joined } else { format!("{cur},{joined}") };
    dev.inject(line, &merged);
}

fn set_link_counters(dev: &Devices, counters: &str) {
    dev.inject("can:link:counters", counters);
}

fn parse_counters(line: &str) -> Option<LinkCounters> {
    if line.trim().is_empty() {
        return None;
    }
    let mut c = LinkCounters::default();
    // xstats is present as a group or not at all: any of its six keys requires
    // all six (deliberately stricter than accepting a partial set).
    let mut xs: [Option<u32>; 6] = [None; 6];
    let mut xs_keys = 0;
    let mut berr_tx = None;
    let mut berr_rx = None;
    for part in line.split(',') {
        let (k, v) = part.split_once('=')?;
        let v = v.trim();
        match k.trim() {
            "bus-error" => {
                xs[0] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "err-warn" => {
                xs[1] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "err-passive" => {
                xs[2] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "bus-off" => {
                xs[3] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "arbit-lost" => {
                xs[4] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "restarts" => {
                xs[5] = Some(v.parse().ok()?);
                xs_keys += 1;
            }
            "rx-err" => c.rx_errors = v.parse().ok()?,
            "tx-err" => c.tx_errors = v.parse().ok()?,
            "rx-drop" => c.rx_dropped = v.parse().ok()?,
            "tx-drop" => c.tx_dropped = v.parse().ok()?,
            "berr-tx" => berr_tx = Some(v.parse().ok()?),
            "berr-rx" => berr_rx = Some(v.parse().ok()?),
            _ => return None,
        }
    }
    if xs_keys > 0 {
        if xs_keys != 6 || xs.iter().any(Option::is_none) {
            return None;
        }
        c.stats = Some(DeviceStats {
            bus_error: xs[0]?,
            error_warning: xs[1]?,
            error_passive: xs[2]?,
            bus_off: xs[3]?,
            arbitration_lost: xs[4]?,
            restarts: xs[5]?,
        });
    }
    match (berr_tx, berr_rx) {
        (None, None) => {}
        (Some(tx), Some(rx)) => c.berr = Some(BerrCounter { tx, rx }),
        _ => return None,
    }
    Some(c)
}

fn parse_state(name: &str) -> LinkState {
    match name.trim() {
        "ERROR-ACTIVE" => LinkState::ErrorActive,
        "ERROR-WARNING" => LinkState::ErrorWarning,
        "ERROR-PASSIVE" => LinkState::ErrorPassive,
        "BUS-OFF" => LinkState::BusOff,
        "STOPPED" => LinkState::Stopped,
        "SLEEPING" => LinkState::Sleeping,
        other => LinkState::Other(other.strip_prefix("STATE-").and_then(|n| n.parse().ok()).unwrap_or(0)),
    }
}

/// The scripted CAN controller: frames and link samples read from the harness
/// `Devices` facade, control frames recorded back into it.
struct ScriptedCan<'a> {
    dev: &'a Devices,
    rx_cursor: Cell<usize>,
    link_cursor: Cell<usize>,
}

impl<'a> ScriptedCan<'a> {
    fn new(dev: &'a Devices) -> ScriptedCan<'a> {
        ScriptedCan { dev, rx_cursor: Cell::new(0), link_cursor: Cell::new(0) }
    }

    fn tokens(&self, line: &str) -> Vec<String> {
        match self.dev.input(line) {
            Some(v) if !v.is_empty() => v.split(',').map(|s| s.to_string()).collect(),
            _ => Vec::new(),
        }
    }
}

impl CanDevice for ScriptedCan<'_> {
    fn recv(&mut self) -> Option<Frame> {
        let tokens = self.tokens("can:rx");
        let i = self.rx_cursor.get();
        if i >= tokens.len() {
            return None;
        }
        self.rx_cursor.set(i + 1);
        let (id, data) = tokens[i].split_once(':')?;
        Some(Frame::new(u32::from_str_radix(id, 16).ok()?, &unhex(data)))
    }

    fn send(&mut self, frame: &Frame) {
        self.dev.record(&format!("can:tx:{:03X}", frame.id), &hex(frame.bytes()));
    }

    fn link_sample(&mut self) -> Option<LinkSample> {
        let tokens = self.tokens("can:link:state");
        if tokens.is_empty() {
            return None;
        }
        // The last entry repeats, so a latched state reads as a latched state
        // does on a real link (`canlink_test.go` `fakeCanLink`).
        let i = self.link_cursor.get().min(tokens.len() - 1);
        self.link_cursor.set(i + 1);
        let tok = &tokens[i];
        if let Some(kind) = tok.strip_prefix("E:") {
            // A failed read: debug-only, does not reset the baseline.
            let _ = kind;
            return None;
        }
        Some(LinkSample {
            state: parse_state(tok),
            counters: parse_counters(&self.dev.input("can:link:counters").unwrap_or_default()),
        })
    }
}

// ------------------------------------------------------------------ scaffolding

fn scripted_service(dir: &std::path::Path) -> Service {
    let store = FileStore::new(dir.join("odometer.json"));
    Service::new(ServiceConfig::default(), Box::new(store))
}

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn push_vehicle(client: &mut Client, state: &str) -> Result<(), Fail> {
    // A running scooter's vehicle-service publishes both rails up; without them
    // every successful vehicle read is `Off` and the ECU would never transmit.
    client
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".to_string(), Val::Text(state.to_string())),
                ("engine-power".to_string(), Val::Text("on".to_string())),
                ("main-power".to_string(), Val::Text("on".to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("push vehicle: {e}")))?;
    Ok(())
}

fn push_battery(client: &mut Client, idx: usize, state: &str, temp: &str) -> Result<(), Fail> {
    let key = if idx == 0 { StateKey::Battery0 } else { StateKey::Battery1 };
    client
        .state_push(
            key,
            &[
                ("state".to_string(), Val::Text(state.to_string())),
                ("temperature-state".to_string(), Val::Text(temp.to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("push battery:{idx}: {e}")))?;
    Ok(())
}

fn field(client: &mut Client, key: StateKey, name: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(name).map(|v| v.to_string()))
}

/// Advance the virtual clock by `ms`, fire the service's timers, then drain its
/// frames and bus-state changes.
fn drive(svc: &mut Service, bus: &mut Client, can: &mut ScriptedCan, clock: &crate::Clock, ms: u64) {
    clock.advance(ms);
    svc.advance_to(bus, can, clock.now_ms());
    svc.pump(bus, can, clock.now_ms());
}

/// Read notifications until an `engine-ecu` state delta carrying `field=want`
/// arrives.
fn find_delta(client: &mut Client, field_name: &str, want: &str) -> Result<(), Fail> {
    for _ in 0..32 {
        match client.next_notification() {
            Ok(Notification::StateDelta { key, changed }) if key == StateKey::EngineEcu => {
                if changed.iter().any(|(n, v)| n == field_name && v.to_string() == want) {
                    return Ok(());
                }
            }
            Ok(_) => continue,
            Err(e) => return Err(Fail::new(format!("next_notification: {e}"))),
        }
    }
    Err(Fail::new(format!("no engine-ecu delta {field_name}={want} arrived")))
}

/// Read one `events:faults` topic entry.
fn find_topic(client: &mut Client) -> Result<(), Fail> {
    for _ in 0..32 {
        match client.next_notification() {
            Ok(Notification::TopicEntry { topic, .. }) if topic == FAULT_TOPIC => return Ok(()),
            Ok(_) => continue,
            Err(e) => return Err(Fail::new(format!("next_notification: {e}"))),
        }
    }
    Err(Fail::new("no events:faults entry arrived"))
}

fn tx_values(dev: &Devices, id: u32) -> Vec<String> {
    let line = format!("can:tx:{id:03X}");
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn link_warn_count(svc: &Service) -> usize {
    svc.link_events().iter().filter(|e| e.level == LinkLevel::Warn).count()
}

// ------------------------------------------------------------------ scenarios

/// ECU-01 — 0x7E0/0x7E1/0x7E2/0x7E3 received → `engine-ecu` fields written and
/// published.
fn ecu_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "parked")?;
    client
        .state_subscribe(StateKey::EngineEcu, "")
        .map_err(|e| Fail::new(format!("subscribe engine-ecu: {e}")))?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("the controller reports voltage/current/rpm, a temperature, an odometer and its KERS state".into());
    push_rx(
        dev,
        &[
            f_status1(4800, -500, 3000, 0, true, false), // 48000 mV, -5000 mA, 3000 rpm, throttle on
            f_status2(20, 0),
            f_status3(1000), // 1000 * 0.1 km calibrated → 107000 m
            f_status4(0x40),
        ],
    );
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);

    let voltage = field(client, StateKey::EngineEcu, "motor:voltage")?;
    check!(voltage.as_deref() == Some("48000"), "motor:voltage={voltage:?}, want 48000");
    let current = field(client, StateKey::EngineEcu, "motor:current")?;
    check!(current.as_deref() == Some("-5000"), "motor:current={current:?}, want -5000");
    let rpm = field(client, StateKey::EngineEcu, "rpm")?;
    check!(rpm.as_deref() == Some("3000"), "rpm={rpm:?}, want 3000");
    let throttle = field(client, StateKey::EngineEcu, "throttle")?;
    check!(throttle.as_deref() == Some("on"), "throttle={throttle:?}, want on");
    let temp = field(client, StateKey::EngineEcu, "temperature")?;
    check!(temp.as_deref() == Some("20"), "temperature={temp:?}, want 20");
    let odometer = field(client, StateKey::EngineEcu, "odometer")?;
    check!(odometer.as_deref() == Some("107000"), "odometer={odometer:?}, want 107000");

    // Published, not merely written: the change produced a bus delta.
    find_delta(client, "motor:voltage", "48000")?;
    Ok(())
}

/// ECU-02 — moving: `raw-speed` plus the calibrated `speed = raw*1.03*1.155556`.
fn ecu_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "ready-to-drive")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("a speed frame of 100 raw".into());
    push_rx(dev, &[f_status1(4800, -500, 3000, 100, false, false)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);

    let raw = field(client, StateKey::EngineEcu, "raw-speed")?;
    check!(raw.as_deref() == Some("100"), "raw-speed={raw:?}, want 100");
    // 100 * 1.03 * 1.155556 = 119.02 → 119, rounded to nearest.
    let speed = field(client, StateKey::EngineEcu, "speed")?;
    check!(speed.as_deref() == Some("119"), "speed={speed:?}, want 119");
    let corrected = field(client, StateKey::EngineEcu, "corrected-speed")?;
    check!(corrected.as_deref() == Some("119"), "corrected-speed={corrected:?}, want 119");

    steps.push("stopping resets the moving average to zero".into());
    push_rx(dev, &[f_status1(4800, -500, 0, 0, false, false)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let speed = field(client, StateKey::EngineEcu, "speed")?;
    check!(speed.as_deref() == Some("0"), "speed={speed:?} after stop, want 0");
    Ok(())
}

/// ECU-03 — the 0x7E2 odometer is persisted, retrying a failed save on the next
/// Status3.
fn ecu_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "parked")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let store = ScriptedStore::new(1);
    let mut svc = Service::new(ServiceConfig::default(), Box::new(store.clone()));

    steps.push("an odometer frame arrives; the first save fails".into());
    push_rx(dev, &[f_status3(1000)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);

    let odometer = field(client, StateKey::EngineEcu, "odometer")?;
    check!(odometer.as_deref() == Some("107000"), "odometer={odometer:?}, want 107000");
    let (_, _, persisted) = svc.odometer_state();
    check!(!persisted, "failed save was recorded as durable");

    steps.push("an identical Status3 retries the failed persistence".into());
    push_rx(dev, &[f_status3(1000)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    check!(store.saved() == Some(107000), "odometer not retried into the store: {:?}", store.saved());
    let (_, _, persisted) = svc.odometer_state();
    check!(persisted, "retried save was not recorded as durable");

    steps.push("an unacknowledged publication is retried; an acknowledged one is not".into());
    // The row's second half (Go
    // `TestAcceptStatus3OdometerRetriesUnacknowledgedPublication`): `on_frame`
    // records `last_live_odometer` only once the bus publish has succeeded, so
    // until then an identical Status3 must request the notification again.
    let mut unacked = Service::new(ServiceConfig::default(), Box::new(ScriptedStore::new(0)));
    let mut unacked_can = ScriptedCan::new(dev);
    unacked
        .ecu_mut()
        .handle_frame(&Frame::new(0x7E2, &1000u32.to_be_bytes()), 0, &mut unacked_can);
    check!(unacked.accept_status3_odometer(), "first valid odometer did not request publication");
    check!(
        unacked.accept_status3_odometer(),
        "identical Status3 did not retry the unacknowledged publication"
    );
    // The main service's odometer publication was acknowledged by the broker
    // above, so an identical Status3 must not request another notification.
    check!(
        !svc.accept_status3_odometer(),
        "identical Status3 re-requested after the publication was acknowledged"
    );
    Ok(())
}

/// ECU-04 — ready-to-drive, battery temp `ideal`, stopped: KERS is enabled 1.5 s
/// after the ready edge, and the `engine-ecu.kers` setting is respected.
fn ecu_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "ready-to-drive")?;
    push_battery(client, 0, "active", "ideal")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("stopped, ideal battery, ready to drive".into());
    push_rx(dev, &[f_status1(4800, -500, 0, 0, false, false)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);

    let reason = field(client, StateKey::EngineEcu, "kers-reason-off")?;
    check!(reason.as_deref() == Some("none"), "kers-reason-off={reason:?}, want none");
    // The boost setting is asserted at start-up (as the Go service does), so a
    // Control frame with the KERS bit clear is expected — but not one with it set.
    check!(
        tx_values(dev, 0x4E0).last().map(String::as_str) == Some("01"),
        "Control frame = {:?}, want 01 before the engine-on delay",
        tx_values(dev, 0x4E0)
    );

    steps.push("1.5 s after ready: the Control frame enables KERS".into());
    drive(&mut svc, &mut bus, &mut can, &clock, 1_500);
    check!(
        tx_values(dev, 0x4E0).last().map(String::as_str) == Some("05"),
        "Control frame = {:?}, want 05 (gear-mode | KERS)",
        tx_values(dev, 0x4E0)
    );

    steps.push("the ECU echoes KERS enabled in Status4".into());
    push_rx(dev, &[f_status4(0x40)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let kers = field(client, StateKey::EngineEcu, "kers")?;
    check!(kers.as_deref() == Some("on"), "kers={kers:?}, want on");

    steps.push("settings engine-ecu.kers = disabled turns KERS back off".into());
    client
        .state_push(StateKey::Settings, &[("engine-ecu.kers".to_string(), Val::Text("disabled".to_string()))])
        .map_err(|e| Fail::new(format!("settings write: {e}")))?;
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    check!(
        tx_values(dev, 0x4E0).last().map(String::as_str) == Some("01"),
        "Control frame after disable = {:?}, want 01 (gear-mode only)",
        tx_values(dev, 0x4E0)
    );
    check!(!svc.kers().enabled(), "KERS still enabled with the setting disabled");
    Ok(())
}

/// ECU-05 — a `cold`/`hot` battery temperature disables KERS with the reason.
fn ecu_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "stand-by")?;
    push_battery(client, 0, "active", "cold")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("the active pack is cold".into());
    push_rx(dev, &[f_status1(4800, -500, 0, 0, false, false)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let reason = field(client, StateKey::EngineEcu, "kers-reason-off")?;
    check!(reason.as_deref() == Some("cold"), "kers-reason-off={reason:?}, want cold");
    let kers = field(client, StateKey::EngineEcu, "kers")?;
    check!(kers.as_deref() == Some("off"), "kers={kers:?}, want off");

    steps.push("the pack becomes hot".into());
    push_battery(client, 0, "active", "hot")?;
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let reason = field(client, StateKey::EngineEcu, "kers-reason-off")?;
    check!(reason.as_deref() == Some("hot"), "kers-reason-off={reason:?}, want hot");
    Ok(())
}

/// ECU-06 — an active fault / a clear: the fault set, the `events:faults` topic
/// and the published `fault:code`, with the debounce on both edges.
fn ecu_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "parked")?;
    client
        .topic_subscribe(FAULT_TOPIC, 0)
        .map_err(|e| Fail::new(format!("subscribe {FAULT_TOPIC}: {e}")))?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("the controller reports over-temperature (code 0x0B)".into());
    push_rx(dev, &[f_status2(25, 0x0B)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);

    let code = field(client, StateKey::EngineEcu, "fault:code")?;
    check!(code.as_deref() == Some("11"), "fault:code={code:?}, want 11");
    let desc = field(client, StateKey::EngineEcu, "fault:description")?;
    check!(desc.as_deref() == Some("Over-temperature"), "fault:description={desc:?}");
    let present = client
        .set_has(FAULT_SET, "11")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(!present, "fault committed before its stability window elapsed");

    steps.push("500 ms of stability commits it: set + topic + publish".into());
    drive(&mut svc, &mut bus, &mut can, &clock, 500);
    let present = client
        .set_has(FAULT_SET, "11")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(present, "committed fault missing from {FAULT_SET}");
    find_topic(client)?;

    steps.push("the controller clears; 5 s of FaultNone retires it".into());
    push_rx(dev, &[f_status2(25, 0)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 5_000);
    let present = client
        .set_has(FAULT_SET, "11")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(!present, "cleared fault still in {FAULT_SET}");
    find_topic(client)?;
    Ok(())
}

/// ECU-07 — the CAN link goes bus-off and recovers: one WARN with the counters on
/// entry, one INFO on recovery, nothing while the state latches.
fn ecu_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "parked")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    set_link_counters(dev, "bus-error=40,err-warn=3,err-passive=4,bus-off=1,arbit-lost=2,restarts=5,rx-err=1,tx-err=120,rx-drop=0,tx-drop=3,berr-tx=255,berr-rx=7");

    steps.push("the link is ERROR-ACTIVE at the first sample".into());
    push_link(dev, &["ERROR-ACTIVE"]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 1_000);

    steps.push("the link latches BUS-OFF".into());
    push_link(dev, &["BUS-OFF"]);
    drive(&mut svc, &mut bus, &mut can, &clock, 1_000);
    // The state is latched: a second sample of the same state must not re-warn.
    drive(&mut svc, &mut bus, &mut can, &clock, 1_000);

    steps.push("the kernel restarts the link".into());
    push_link(dev, &["ERROR-ACTIVE"]);
    drive(&mut svc, &mut bus, &mut can, &clock, 1_000);

    let warns: Vec<_> = svc
        .link_events()
        .iter()
        .filter(|e| e.level == LinkLevel::Warn)
        .collect();
    check!(warns.len() == 1, "bus-off warned {} times, want once", warns.len());
    let warn = warns[0];
    check!(warn.to == LinkState::BusOff, "warn target {:?}, want BUS-OFF", warn.to);
    check!(
        warn.from == Some(LinkState::ErrorActive),
        "warn prior state {:?}, want ERROR-ACTIVE",
        warn.from
    );
    check!(warn.counters.is_some(), "bus-off warning carried no counters");

    let recoveries = svc
        .link_events()
        .iter()
        .filter(|e| e.level == LinkLevel::Info && e.from == Some(LinkState::BusOff))
        .count();
    check!(recoveries == 1, "recovery logged {} times, want once", recoveries);
    check!(link_warn_count(&svc) == 1, "the bus-off warning repeated");
    Ok(())
}

/// ECU-08 — a throttle change publishes `throttle` on/off.
fn ecu_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    push_vehicle(client, "parked")?;
    client
        .state_subscribe(StateKey::EngineEcu, "")
        .map_err(|e| Fail::new(format!("subscribe engine-ecu: {e}")))?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut can = ScriptedCan::new(dev);
    let mut svc = scripted_service(socket.parent().expect("run dir"));

    steps.push("the throttle is released".into());
    push_rx(dev, &[f_status1(4800, -500, 3000, 0, false, false)]);
    svc.start(&mut bus, &mut can, 0);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let throttle = field(client, StateKey::EngineEcu, "throttle")?;
    check!(throttle.as_deref() == Some("off"), "throttle={throttle:?}, want off");

    steps.push("the throttle is opened".into());
    push_rx(dev, &[f_status1(4800, -500, 3000, 0, true, false)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let throttle = field(client, StateKey::EngineEcu, "throttle")?;
    check!(throttle.as_deref() == Some("on"), "throttle={throttle:?}, want on");
    find_delta(client, "throttle", "on")?;

    steps.push("the throttle is released again".into());
    push_rx(dev, &[f_status1(4800, -500, 3000, 0, false, false)]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let throttle = field(client, StateKey::EngineEcu, "throttle")?;
    check!(throttle.as_deref() == Some("off"), "throttle={throttle:?}, want off");
    find_delta(client, "throttle", "off")?;

    steps.push("a Votol controller reports no throttle: its IDs leave `throttle` off".into());
    // Votol's CAN IDs (0x90261xxx) are outside the Bosch 0x7E0-range this port
    // decodes, so a Votol frame must never turn `throttle` on (ecu.md: "Votol
    // ECU does not report throttle state … always reports off").
    push_rx(dev, &[frame_token(0x9026105A, &[0xFF; 8])]);
    drive(&mut svc, &mut bus, &mut can, &clock, 0);
    let throttle = field(client, StateKey::EngineEcu, "throttle")?;
    check!(throttle.as_deref() == Some("off"), "Votol frame turned throttle={throttle:?}, want off");
    Ok(())
}

// ------------------------------------------------------------------ scripted store

/// A store that fails the first `fail_next` saves, then records the value. A disk
/// is as much hardware as the controller is, so it is scripted, not the service.
/// The counters are `Rc`-shared so the scenario can observe the service's own
/// store through a clone it handed to it.
#[derive(Clone)]
struct ScriptedStore {
    fail_next: std::rc::Rc<std::cell::Cell<usize>>,
    saved: std::rc::Rc<std::cell::Cell<Option<u32>>>,
}

impl ScriptedStore {
    fn new(fail_next: usize) -> ScriptedStore {
        ScriptedStore {
            fail_next: std::rc::Rc::new(std::cell::Cell::new(fail_next)),
            saved: std::rc::Rc::new(std::cell::Cell::new(None)),
        }
    }

    fn saved(&self) -> Option<u32> {
        self.saved.get()
    }
}

impl Store for ScriptedStore {
    fn load(&mut self) -> Result<Option<u32>, String> {
        Ok(None)
    }

    fn save(&mut self, odometer: u32) -> Result<(), String> {
        if self.fail_next.get() > 0 {
            self.fail_next.set(self.fail_next.get() - 1);
            return Err("scripted store: write failed".to_string());
        }
        self.saved.set(Some(odometer));
        Ok(())
    }
}

// ------------------------------------------------------------------ registry

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "ECU-01",
        title: "0x7E0/0x7E1/0x7E2/0x7E3 received → engine-ecu fields written + published",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_01,
    },
    Scenario {
        id: "ECU-02",
        title: "speed frames: raw-speed + calibrated speed = raw*1.03*1.155556",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_02,
    },
    Scenario {
        id: "ECU-03",
        title: "odometer frame persisted; a failed save retried on the next Status3",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_03,
    },
    Scenario {
        id: "ECU-04",
        title: "ready + ideal + stopped → KERS on after 1.5 s; engine-ecu.kers respected",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_04,
    },
    Scenario {
        id: "ECU-05",
        title: "battery cold/hot → kers=off, kers-reason-off=cold|hot",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_05,
    },
    Scenario {
        id: "ECU-06",
        title: "fault active/clears → engine-ecu:fault set + events:faults + fault published",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_06,
    },
    Scenario {
        id: "ECU-07",
        title: "CAN link bus-off → one WARN with counters, one INFO on recovery",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_07,
    },
    Scenario {
        id: "ECU-08",
        title: "throttle changes → throttle on/off published",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ecu_08,
    },
];
