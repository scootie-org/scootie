//! VS-01…VS-21 + BOT-03 — the vehicle service.
//!
//! The unit under test is `scootie_vehicle::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client) and the harness
//! `Devices` facade standing in for the GPIO lines,
//! the PWM LED and the `usb0` link, and the harness virtual clock standing in
//! for time — so the 1 s park debounce, the 200 ms seatbox pulse, the 5 s
//! shutdown dwell, the 800 ms blinker cycle and the 30 s usb0-gate wait are all
//! exercised without a single wall-clock sleep. Nothing about the system under
//! test is mocked: the vehicle service is its own code, the bus is a real
//! process, and every hardware action it claims is read back out of the device
//! record.
//!
//! The two seams this file pins down for the rest of the system:
//!
//! * the **settings state-ready barrier** — `Service::start` refuses to
//!   run unless the broker reports the settings capability seeded, and the
//!   scenarios assert the seeded-field count it observed (VS-01);
//! * **LNK-02** — `system.dashboard-power` is published whenever the dashboard
//!   rail changes (VS-02).
//!
//! The physical half — the real gpiod/PWM lines, the handlebar-lock solenoid on
//! the bench, the DBC's actual power rail — is the H3 row set in
//! `HARDWARE-CHECKLIST.md`, deferred.

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use scootie_vehicle::consts::*;
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;


// ------------------------------------------------------------------ scripted hw

/// The GPIO/LED/link backend over the harness `Devices` stub. Inputs are
/// injected by the scenario (`in:<line>`), outputs are recorded (`out:<line>`).
pub(crate) struct ScriptedHw<'a> {
    pub(crate) dev: &'a Devices,
}

impl VehicleHardware for ScriptedHw<'_> {
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        Ok(self.dev.input(&format!("in:{line}")).as_deref() == Some("1"))
    }
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        self.dev
            .record(&format!("out:{line}"), if value { "1" } else { "0" });
        Ok(())
    }
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        self.dev.record("cue", &cue.to_string());
        Ok(())
    }
    fn set_dbc_led(&mut self, color: &str, brightness: u8) -> Result<(), HwError> {
        self.dev.record("dbc_led", &format!("{color}:{brightness}"));
        Ok(())
    }
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
}

// ------------------------------------------------------------------ scaffolding

pub(crate) fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn set_input(dev: &Devices, line: &str, value: bool) {
    dev.inject(&format!("in:{line}"), if value { "1" } else { "0" });
}

/// Seed the four physical conditions a scenario always depends on.
pub(crate) fn defaults(dev: &Devices) {
    set_input(dev, IN_KICKSTAND, true);
    set_input(dev, IN_BRAKE_LEFT, false);
    set_input(dev, IN_BRAKE_RIGHT, false);
    set_input(dev, IN_SEATBOX_LOCK_SENSOR, true);
    set_input(dev, IN_HANDLEBAR_LOCK_SENSOR, true);
}

fn veh(client: &mut Client, field: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(StateKey::Vehicle)
        .map_err(|e| Fail::new(format!("state_get(vehicle): {e}")))?;
    Ok(h.get(field).map(|v| v.to_string()))
}

fn state_of(client: &mut Client) -> Result<String, Fail> {
    Ok(veh(client, "state")?.unwrap_or_default())
}

fn push(client: &mut Client, key: StateKey, field: &str, value: &str) -> Result<(), Fail> {
    client
        .state_push(key, &[(field.to_string(), Val::Text(value.to_string()))])
        .map_err(|e| Fail::new(format!("state_push {field}={value}: {e}")))?;
    Ok(())
}

fn send(client: &mut Client, queue: &str, payload: &str) -> Result<(), Fail> {
    client
        .queue_send(queue, payload.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send {queue}={payload}: {e}")))
}

fn drive(svc: &mut Service, bus: &mut Client, hw: &mut ScriptedHw, clock: &crate::Clock, ms: u64) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, hw);
}

fn actions(dev: &Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn cue_count(dev: &Devices, cue: u8) -> usize {
    actions(dev, "cue")
        .iter()
        .filter(|c| c.parse::<u8>().ok() == Some(cue))
        .count()
}

/// Did the service ever drive `line` to `value`?
fn drove(dev: &Devices, line: &str, value: bool) -> bool {
    actions(dev, &format!("out:{line}"))
        .iter()
        .any(|v| v == if value { "1" } else { "0" })
}

/// The last value the service drove onto `line`, if any.
fn last_out(dev: &Devices, line: &str) -> Option<String> {
    actions(dev, &format!("out:{line}")).pop()
}

/// The members of a bus set, read through the scenario's own client.
fn set_members(client: &mut Client, set: &str) -> Result<Vec<String>, Fail> {
    client
        .set_all(set)
        .map_err(|e| Fail::new(format!("set_all({set}): {e}")))
}

fn record_state(trace: &mut crate::Trace, state: &str) {
    trace.push(TraceEvent::StateSet {
        key: "vehicle".to_string(),
        field: "state".to_string(),
        value: state.to_string(),
    });
}

/// Reach `parked` from stand-by the way the system does: unlock.
fn to_parked(
    svc: &mut Service,
    bus: &mut Client,
    hw: &mut ScriptedHw,
    client: &mut Client,
) -> Result<(), Fail> {
    send(client, Q_STATE, "unlock")?;
    svc.drain_commands(bus, hw);
    Ok(())
}

// -------------------------------------------------------------------- scenarios

/// VS-01 — cold boot: `vehicle.state = stand-by` and the initial sensor states
/// published.
fn vs_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };

    steps.push("cold boot: hardware init done, nothing else holds the vehicle".into());
    let seeded = svc
        .start(&mut bus, &mut hw)
        .map_err(|e| Fail::new(format!("start refused (settings barrier): {e}")))?;
    check!(
        seeded > 0,
        "seeded settings fields = {seeded}, want > 0 (settings barrier)"
    );

    let state = state_of(client)?;
    check!(
        state == "stand-by",
        "vehicle.state={state:?}, want stand-by"
    );
    record_state(trace, "stand-by");

    let kickstand = veh(client, "kickstand")?;
    check!(
        kickstand.as_deref() == Some("down"),
        "kickstand={kickstand:?}"
    );
    let seatbox = veh(client, "seatbox:lock")?;
    check!(
        seatbox.as_deref() == Some("closed"),
        "seatbox:lock={seatbox:?}"
    );
    let brake_l = veh(client, "brake:left")?;
    check!(brake_l.as_deref() == Some("off"), "brake:left={brake_l:?}");
    let handlebar = veh(client, "handlebar:lock-sensor")?;
    check!(
        handlebar.as_deref() == Some("unlocked"),
        "handlebar:lock-sensor={handlebar:?}"
    );
    steps.push("initial sensor states published".into());
    Ok(())
}

/// VS-02 — `unlock` from stand-by with a ready dashboard and the kickstand up
/// reaches `ready-to-drive`; engine power is enabled; `system.dashboard-power`
/// is published (LNK-02); GPIO runs before the state publish (BOT-03 ordering).
fn vs_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;

    steps.push("unlock: stand-by -> parked (the dashboard rail comes up)".into());
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    let parked = state_of(client)?;
    check!(
        parked == "parked",
        "after unlock state={parked:?}, want parked"
    );

    steps.push("the dashboard boots and reports ready; kickstand is up".into());
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);

    let state = state_of(client)?;
    check!(
        state == "ready-to-drive",
        "state={state:?}, want ready-to-drive"
    );
    record_state(trace, "ready-to-drive");

    let engine = veh(client, "engine-power")?;
    check!(
        engine.as_deref() == Some("on"),
        "engine-power={engine:?}, want on (motor enabled)"
    );
    check!(
        drove(dev, OUT_ENGINE_POWER, true),
        "engine_power GPIO was never driven on"
    );
    let sys = client
        .state_get(StateKey::System)
        .map_err(|e| Fail::new(format!("state_get(system): {e}")))?;
    let dash = sys.get("dashboard-power").map(|v| v.to_string());
    check!(
        dash.as_deref() == Some("on"),
        "system.dashboard-power={dash:?} (LNK-02 seam)"
    );

    let gpio = svc.journal_pos("gpio:engine_power=1");
    let published = svc.journal_pos("bus:vehicle.state=ready-to-drive");
    check!(
        matches!((gpio, published), (Some(g), Some(p)) if g < p),
        "GPIO must precede the state publish: gpio={gpio:?} publish={published:?}"
    );
    check!(
        svc.journal_pos("queue:scooter:governor=ondemand").is_some(),
        "leaving stand-by must request the CPU governor (scooter:governor ondemand)"
    );
    Ok(())
}

/// VS-03 — `unlock` with the kickstand down (or a dashboard that never becomes
/// ready) stops at `parked`.
fn vs_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;

    steps.push("unlock with the kickstand down: no drive readiness".into());
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "state={state:?}, want parked (kickstand down)"
    );

    steps.push("kickstand up but the dashboard is not ready: still parked".into());
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    push(client, StateKey::Dashboard, "ready", "false")?;
    svc.pump(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "state={state:?}, want parked (dashboard not ready)"
    );
    Ok(())
}

/// VS-04 — kickstand down in `ready-to-drive` parks after the 1 s debounce.
fn vs_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "setup: not ready-to-drive"
    );
    record_state(trace, "ready-to-drive");

    steps.push("kickstand down: deferred by the 1 s park debounce".into());
    set_input(dev, IN_KICKSTAND, true);
    svc.input(IN_KICKSTAND, true, &mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "park must be suppressed inside the debounce window"
    );

    drive(&mut svc, &mut bus, &mut hw, &clock, 1_000);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "after the debounce state={state:?}, want parked"
    );
    record_state(trace, "parked");
    Ok(())
}

/// VS-05 — `parked`, kickstand up, all conditions met → `ready-to-drive`.
fn vs_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);

    steps.push("kickstand up with the dashboard ready and the handlebar unlocked".into());
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "ready-to-drive",
        "state={state:?}, want ready-to-drive"
    );
    record_state(trace, "ready-to-drive");
    Ok(())
}

/// VS-06 — `parked`, dashboard **not** ready, kickstand up, both brakes held:
/// seatbox button → `ready-to-drive`, RTD cue played once.
fn vs_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("kickstand up, both brakes held, dashboard still dark".into());
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, true);
        svc.input(line, true, &mut bus, &mut hw);
    }
    check!(
        !svc.dashboard_ready(),
        "precondition: dashboard must not be ready"
    );
    check!(state_of(client)? == "parked", "precondition: not parked");

    steps.push("seatbox button: manual ready-to-drive".into());
    set_input(dev, IN_SEATBOX_BUTTON, true);
    svc.input(IN_SEATBOX_BUTTON, true, &mut bus, &mut hw);

    let state = state_of(client)?;
    check!(
        state == "ready-to-drive",
        "state={state:?}, want ready-to-drive"
    );
    record_state(trace, "ready-to-drive");
    check!(
        cue_count(dev, CUE_PARKED_TO_DRIVE) >= 1,
        "the RTD cue (main light) was not played: cues={:?}",
        actions(dev, "cue")
    );
    Ok(())
}

/// VS-07 — `parked` with the seatbox open, a keycard tap while not activating
/// waits for the seatbox to close.
fn vs_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_SEATBOX_LOCK_SENSOR, false); // seatbox open
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    check!(state_of(client)? == "parked", "precondition: not parked");
    record_state(trace, "parked");

    steps.push(
        "keycard tap while the rider is not activating (kickstand down, seatbox open)".into(),
    );
    push(client, StateKey::Keycard, "authentication", "1")?;
    svc.pump(&mut bus, &mut hw);

    let state = state_of(client)?;
    check!(
        state == "waiting-seatbox",
        "state={state:?}, want waiting-seatbox"
    );
    record_state(trace, "waiting-seatbox");
    Ok(())
}

/// VS-08 — `waiting-seatbox` + the seatbox closes → `shutting-down`: the wait
/// proceeds with the lock.
fn vs_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_SEATBOX_LOCK_SENSOR, false); // seatbox open
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("keycard tap while the rider is not activating -> waiting-seatbox".into());
    push(client, StateKey::Keycard, "authentication", "1")?;
    svc.pump(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(state == "waiting-seatbox", "precondition: state={state:?}");
    record_state(trace, "waiting-seatbox");

    steps.push("the rider closes the seatbox: the wait proceeds with the lock".into());
    set_input(devices, IN_SEATBOX_LOCK_SENSOR, true);
    svc.input(IN_SEATBOX_LOCK_SENSOR, true, &mut bus, &mut hw);
    svc.pump(&mut bus, &mut hw);

    let state = state_of(client)?;
    check!(
        state == "shutting-down",
        "state={state:?}, want shutting-down"
    );
    record_state(trace, "shutting-down");
    Ok(())
}

/// VS-09 — `parked`, `lock` → `shutting-down`, then `stand-by` after the ~5 s
/// dwell; the DBC is told to halt.
fn vs_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    record_state(trace, "parked");

    steps.push("fresh stopped ECU proof and bars in the detent permit locking".into());
    set_input(dev, IN_HANDLEBAR_POSITION, true);
    for sequence in [1, 2] {
        client.state_push(StateKey::EngineEcu, &[
            ("motion:source".into(), Val::Text("scripted-ecu".into())),
            ("motion:sequence".into(), Val::Int(sequence)),
            ("motion:sample-boottime-ms".into(), Val::Int(svc.now() as i64)),
            ("motion:stopped".into(), Val::Bool(true)),
        ]).map_err(Fail::new)?;
        svc.pump(&mut bus, &mut hw);
    }
    steps.push("lock: shutting down".into());
    send(client, Q_STATE, "lock")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "shutting-down",
        "state={state:?}, want shutting-down"
    );
    record_state(trace, "shutting-down");
    check!(
        svc.journal_pos("queue:dbc:command=poweroff").is_some(),
        "the DBC was never asked to halt"
    );
    check!(
        last_out(dev, OUT_ENGINE_POWER).as_deref() == Some("1"),
        "engine power must stay on while steering lock is being verified"
    );

    check!(drove(dev, OUT_HANDLEBAR_LOCK_CLOSE, true), "fresh stopped proof should permit the close pulse");
    set_input(dev, IN_HANDLEBAR_LOCK_SENSOR, false); // the bench's successful actuator response
    steps.push("sensor confirms the lock, then the shutdown dwell expires".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);
    let state = state_of(client)?;
    check!(
        state == "stand-by",
        "after the dwell state={state:?}, want stand-by"
    );
    record_state(trace, "stand-by");
    check!(last_out(dev, OUT_ENGINE_POWER).as_deref() == Some("0"), "verified lock must release engine power");
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() == Some("0"),
        "dashboard power must be cut on standby"
    );
    Ok(())
}

/// VS-10 — `parked` + hop-on engage / engage-learning / release.
fn vs_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("engage hop-on".into());
    send(client, Q_HOP_ON, "engage")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(state == "hop-on", "state={state:?}, want hop-on");
    record_state(trace, "hop-on");

    steps.push("release hop-on".into());
    send(client, Q_HOP_ON, "release")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(state == "parked", "state={state:?}, want parked");
    record_state(trace, "parked");

    steps.push("engage hop-on learning".into());
    send(client, Q_HOP_ON, "engage-learning")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "hop-on-learning",
        "state={state:?}, want hop-on-learning"
    );
    record_state(trace, "hop-on-learning");

    steps.push("release learning".into());
    send(client, Q_HOP_ON, "release")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "state={state:?}, want parked after release"
    );
    Ok(())
}

/// VS-11 — the auto-standby timer fires inside the hop-on family and shuts the
/// vehicle down (the parent-owned timer survives the sibling transition).
fn vs_11(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("engage hop-on (the at-rest timer keeps running)".into());
    send(client, Q_HOP_ON, "engage")?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(state_of(client)? == "hop-on", "setup: not hop-on");
    record_state(trace, "hop-on");

    steps.push("the auto-standby timer fires".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 2_000);
    let state = state_of(client)?;
    check!(
        state == "shutting-down",
        "state={state:?}, want shutting-down"
    );
    record_state(trace, "shutting-down");
    Ok(())
}

/// VS-12 — `force-lock` from a locked state shuts down **without** engaging the
/// handlebar lock.
fn vs_12(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "setup: not ready-to-drive"
    );

    let lock_writes_before = actions(dev, &format!("out:{OUT_HANDLEBAR_LOCK_CLOSE}")).iter().filter(|v| *v == "1").count();
    steps.push("force-lock from ready-to-drive".into());
    send(client, Q_STATE, "force-lock")?;
    svc.drain_commands(&mut bus, &mut hw);
    let state = state_of(client)?;
    check!(
        state == "shutting-down",
        "state={state:?}, want shutting-down"
    );
    record_state(trace, "shutting-down");
    check!(
        actions(dev, &format!("out:{OUT_HANDLEBAR_LOCK_CLOSE}")).iter().filter(|v| *v == "1").count() == lock_writes_before,
        "force-lock must NOT engage the handlebar lock"
    );

    steps.push("the dwell expires and the vehicle stands by".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);
    let state = state_of(client)?;
    check!(state == "stand-by", "state={state:?}, want stand-by");
    record_state(trace, "stand-by");
    Ok(())
}

/// VS-14 — three keycard taps inside the window, with a brake held, force the
/// vehicle to stand-by without locking the handlebar.
fn vs_14(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "setup: not ready-to-drive"
    );
    record_state(trace, "ready-to-drive");

    steps.push("hold the left brake lever".into());
    set_input(dev, IN_BRAKE_LEFT, true);
    svc.input(IN_BRAKE_LEFT, true, &mut bus, &mut hw);

    let lock_writes_before = actions(dev, &format!("out:{OUT_HANDLEBAR_LOCK_CLOSE}")).iter().filter(|v| *v == "1").count();
    steps.push("three keycard taps inside the 3 s window".into());
    for tap in 1..=KEYCARD_FORCE_STANDBY_TAPS {
        push(client, StateKey::Keycard, "authentication", &tap.to_string())?;
        svc.pump(&mut bus, &mut hw);
    }
    let state = state_of(client)?;
    check!(
        state == "shutting-down",
        "state={state:?}, want shutting-down"
    );
    check!(
        actions(dev, &format!("out:{OUT_HANDLEBAR_LOCK_CLOSE}")).iter().filter(|v| *v == "1").count() == lock_writes_before,
        "the force-standby gesture must not engage the handlebar lock"
    );

    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);
    let state = state_of(client)?;
    check!(state == "stand-by", "state={state:?}, want stand-by");
    record_state(trace, "stand-by");
    Ok(())
}

/// VS-15 — the hop-on family gates its physical inputs declaratively: no horn,
/// no brake cue, no seatbox open; and the learning sibling adds no LED cue of
/// its own.
fn vs_15(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("engage hop-on, then press horn / brake / seatbox".into());
    send(client, Q_HOP_ON, "engage")?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(state_of(client)? == "hop-on", "setup: not hop-on");

    for (line, value) in [
        (IN_HORN_BUTTON, true),
        (IN_BRAKE_LEFT, true),
        (IN_SEATBOX_BUTTON, true),
    ] {
        set_input(dev, line, value);
        svc.input(line, value, &mut bus, &mut hw);
    }
    check!(!drove(dev, OUT_HORN, true), "horn must be gated in hop-on");
    check!(
        cue_count(dev, CUE_BRAKE_OFF_TO_ON) == 0,
        "the brake LED cue must be gated in hop-on"
    );
    check!(
        !drove(dev, OUT_SEATBOX_LOCK, true),
        "the seatbox must not open in hop-on"
    );
    check!(
        state_of(client)? == "hop-on",
        "hop-on must not transition on a physical input"
    );

    steps.push("hop-on-learning: same gating, and no cue of its own".into());
    send(client, Q_HOP_ON, "release")?;
    svc.drain_commands(&mut bus, &mut hw);
    send(client, Q_HOP_ON, "engage-learning")?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        state_of(client)? == "hop-on-learning",
        "setup: not hop-on-learning"
    );

    let cues_before = actions(dev, "cue").len();
    for (line, value) in [
        (IN_HORN_BUTTON, true),
        (IN_BRAKE_LEFT, true),
        (IN_SEATBOX_BUTTON, true),
    ] {
        set_input(dev, line, value);
        svc.input(line, value, &mut bus, &mut hw);
    }
    check!(
        !drove(dev, OUT_HORN, true),
        "horn must be gated in hop-on-learning"
    );
    check!(
        actions(dev, "cue").len() == cues_before,
        "the learning sibling must play no cue at all"
    );
    check!(
        state_of(client)? == "hop-on-learning",
        "hop-on-learning must not transition on a physical input"
    );
    Ok(())
}

/// VS-16 — the brake-hold hibernation sequence: both brakes held in `parked`
/// start the silent hold (still published as `parked`), which advances after
/// 15 s to the `waiting-hibernation` confirmation window; releasing the levers
/// does not confirm, and the 30 s window expiring cancels back to `parked`.
///
/// The timings (`HibernationInitialTimeout` 15 s, `HibernationConfirmTimeout`
/// 30 s, `HibernationForceTimeout` 15 s, `HibernationFinalTimeout` 3 s) are
/// imported through the crate's consts.
fn vs_16(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    check!(state_of(client)? == "parked", "setup: not parked");
    record_state(trace, "parked");

    steps.push(
        "both brakes held in parked: the silent 15 s hold (still published as parked)".into(),
    );
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, true);
        svc.input(line, true, &mut bus, &mut hw);
    }
    check!(
        state_of(client)? == "parked",
        "the initial hold must stay silently parked, state={:?}",
        state_of(client)?
    );

    steps.push("15 s elapse: the hold advances to the confirmation window".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, T_HIBERNATION_INITIAL);
    let state = state_of(client)?;
    check!(
        state == "waiting-hibernation",
        "state={state:?}, want waiting-hibernation"
    );
    record_state(trace, "waiting-hibernation");

    steps.push("the rider releases the levers: that must not confirm the request".into());
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, false);
        svc.input(line, false, &mut bus, &mut hw);
    }
    check!(
        state_of(client)? == "waiting-hibernation",
        "releasing the levers must not confirm the request"
    );

    steps.push("the 30 s confirmation window expires: back to parked".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, T_HIBERNATION_CONFIRM);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "state={state:?}, want parked after the window"
    );
    record_state(trace, "parked");
    Ok(())
}

/// The `scooter.brake-hibernation` gate: the
/// setting gates **entry** to the brake-hold sequence, not the cancel. Turning
/// it off mid-hold still lets the released levers cancel the hold; with it off,
/// holding both levers in `parked` goes nowhere. The gate is a guard on the
/// FSM's `parked -> hibernation-initial-hold` transition
/// (`fsm/definition.go` `IsBrakeHibernationEnabled`), which is why a
/// mid-sequence change cannot strand the rider
/// (`TestBrakeHibernation_SettingGatesEntryNotCancel`).
fn vs_17(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    check!(state_of(client)? == "parked", "setup: not parked");

    steps.push("both brakes held with the setting (default enabled): the hold arms".into());
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, true);
        svc.input(line, true, &mut bus, &mut hw);
    }
    check!(
        svc.journal_pos("fsm:hibernation-initial-hold").is_some(),
        "the default-enabled setting must open the gate"
    );

    steps.push("the rider disables scooter.brake-hibernation mid-hold".into());
    push(client, StateKey::Settings, S_BRAKE_HIBERNATION, "disabled")?;
    svc.pump(&mut bus, &mut hw);

    steps.push("releasing the levers still cancels: the setting gates entry, not cancel".into());
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, false);
        svc.input(line, false, &mut bus, &mut hw);
    }
    let state = state_of(client)?;
    check!(
        state == "parked",
        "releasing the levers must cancel the hold, state={state:?}"
    );
    record_state(trace, "parked");

    steps.push("with the setting disabled, holding both levers again goes nowhere".into());
    for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
        set_input(dev, line, true);
        svc.input(line, true, &mut bus, &mut hw);
    }
    check!(
        state_of(client)? == "parked",
        "a disabled setting must block a fresh hold"
    );
    let holds = svc
        .journal()
        .iter()
        .filter(|l| l.contains("fsm:hibernation-initial-hold"))
        .count();
    check!(
        holds == 1,
        "only the first hold may have armed, saw {holds}"
    );
    Ok(())
}

/// VS-18 — `scooter:seatbox open` pulses the solenoid for 200 ms and publishes
/// `seatbox:opened`.
fn vs_18(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    client
        .topic_subscribe(TOPIC_VEHICLE, 0)
        .map_err(|e| Fail::new(format!("topic_subscribe: {e}")))?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    record_state(trace, "parked");

    steps.push("open the seatbox".into());
    send(client, Q_SEATBOX, "open")?;
    svc.drain_commands(&mut bus, &mut hw);

    check!(
        drove(dev, OUT_SEATBOX_LOCK, true),
        "the seatbox solenoid was never pulsed"
    );
    let published = next_topic(client)?;
    check!(
        published == "seatbox:opened",
        "topic payload={published:?}, want seatbox:opened"
    );

    steps.push("the 200 ms pulse coasts".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 200);
    check!(
        last_out(dev, OUT_SEATBOX_LOCK).as_deref() == Some("0"),
        "the solenoid must be released after 200 ms"
    );
    Ok(())
}

/// VS-19 — in `ready-to-drive` the engine brake follows the levers, the LED
/// cue tracks the edges and `brake:left`/`brake:right` are published.
fn vs_19(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "setup: not ready-to-drive"
    );
    record_state(trace, "ready-to-drive");

    steps.push("press the left brake lever".into());
    set_input(dev, IN_BRAKE_LEFT, true);
    svc.input(IN_BRAKE_LEFT, true, &mut bus, &mut hw);
    check!(
        last_out(dev, OUT_ENGINE_BRAKE).as_deref() == Some("1"),
        "engine brake must follow the lever in drive"
    );
    check!(
        cue_count(dev, CUE_BRAKE_OFF_TO_ON) >= 1,
        "brake-on cue not played"
    );
    let l = veh(client, "brake:left")?;
    check!(l.as_deref() == Some("on"), "brake:left={l:?}");

    steps.push("release it".into());
    set_input(dev, IN_BRAKE_LEFT, false);
    svc.input(IN_BRAKE_LEFT, false, &mut bus, &mut hw);
    check!(
        last_out(dev, OUT_ENGINE_BRAKE).as_deref() == Some("0"),
        "engine brake must release with the last lever"
    );
    check!(
        cue_count(dev, CUE_BRAKE_ON_TO_OFF) >= 1,
        "brake-off cue not played"
    );
    let l = veh(client, "brake:left")?;
    check!(l.as_deref() == Some("off"), "brake:left={l:?}");
    Ok(())
}

/// VS-20 — the physical blinker switch drives the 800 ms cycle, cues 9…12 and
/// `blinker:state` + `blinker:start_nanos`.
fn vs_20(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);
    record_state(trace, "parked");

    steps.push("blinker switch left".into());
    set_input(dev, IN_BLINKER_LEFT, true);
    svc.input(IN_BLINKER_LEFT, true, &mut bus, &mut hw);
    check!(
        cue_count(dev, CUE_BLINK_LEFT) >= 1,
        "left blinker cue not played"
    );
    let st = veh(client, "blinker:state")?;
    check!(st.as_deref() == Some("left"), "blinker:state={st:?}");
    let start = veh(client, "blinker:start_nanos")?;
    check!(
        start
            .as_deref()
            .map(|v| v != "0" && !v.is_empty())
            .unwrap_or(false),
        "blinker:start_nanos={start:?}, want a non-zero anchor"
    );
    record_state(trace, "blinker-left");

    steps.push("one 800 ms cycle replays the cue".into());
    let before = cue_count(dev, CUE_BLINK_LEFT);
    drive(&mut svc, &mut bus, &mut hw, &clock, 800);
    check!(
        cue_count(dev, CUE_BLINK_LEFT) > before,
        "the blinker cycle did not replay after 800 ms"
    );

    steps.push("switch both (hazard): right on while left is held".into());
    set_input(dev, IN_BLINKER_RIGHT, true);
    svc.input(IN_BLINKER_RIGHT, true, &mut bus, &mut hw);
    check!(cue_count(dev, CUE_BLINK_BOTH) >= 1, "hazard cue not played");
    let st = veh(client, "blinker:state")?;
    check!(st.as_deref() == Some("both"), "blinker:state={st:?}");

    steps.push("off: both switches released".into());
    for line in [IN_BLINKER_LEFT, IN_BLINKER_RIGHT] {
        set_input(dev, line, false);
        svc.input(line, false, &mut bus, &mut hw);
    }
    check!(
        cue_count(dev, CUE_BLINK_NONE) >= 1,
        "blinker-off cue not played"
    );
    let st = veh(client, "blinker:state")?;
    check!(st.as_deref() == Some("off"), "blinker:state={st:?}");
    Ok(())
}

/// VS-21 — the 1 s debounce suppresses a spurious park after a kickstand flip.
fn vs_21(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    // the debounce window from any earlier entry is long gone
    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);

    steps.push("kickstand up: ready to drive".into());
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "setup: not ready-to-drive"
    );
    record_state(trace, "ready-to-drive");

    steps.push("kickstand flips back down 100 ms later".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 100);
    set_input(dev, IN_KICKSTAND, true);
    svc.input(IN_KICKSTAND, true, &mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "the debounce must suppress the spurious park"
    );

    steps.push("once the window closes the park goes through".into());
    drive(&mut svc, &mut bus, &mut hw, &clock, 900);
    let state = state_of(client)?;
    check!(
        state == "parked",
        "state={state:?}, want parked after the window"
    );
    record_state(trace, "parked");
    Ok(())
}

/// BOT-03 — `ready-to-drive` requires dashboard readiness, and the GPIO writes
/// run before the state publish.
fn bot_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;

    steps.push("kickstand up with the dashboard still dark: not ready to drive".into());
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    check!(
        !svc.dashboard_ready(),
        "precondition: dashboard must not be ready"
    );
    check!(
        state_of(client)? == "parked",
        "is_ready_to_drive() must be false while the dashboard is dark"
    );

    steps.push("the dashboard reports ready: GPIO, then the state publish".into());
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "state must be ready-to-drive"
    );

    let engine = svc.journal_pos("gpio:engine_power=1");
    let dashboard = svc.journal_pos(&format!("gpio:{OUT_DASHBOARD_POWER}=1"));
    let published = svc.journal_pos("bus:vehicle.state=ready-to-drive");
    check!(
        matches!((engine, dashboard, published), (Some(e), Some(d), Some(p)) if e < p && d < p),
        "GPIO must run before the state publish: engine={engine:?} dashboard={dashboard:?} publish={published:?}"
    );
    Ok(())
}

// The deferred dashboard cut's interval is the implementation's own —
// `consts::T_DASHBOARD_CUT_DELAY` (5 000 ms, `redis_handlers.go:853-860`),
// imported through the glob above so the assertion cannot drift from it.

/// VS-13 — the DBC/OTA update in progress. Rather than a separate `updating`
/// FSM state, `start-dbc` latches the `vehicle.dbc-updating` flag, raises the
/// suspend-only `power:inhibits` member, powers the dashboard rail and arms a
/// watchdog, all without touching the state machine. `complete-dbc` clears the
/// flag and, in `stand-by`, sends `EvDbcUpdateComplete` so the FSM gives the
/// DBC a clean shutdown; an update that goes quiet past the watchdog (15 min,
/// or 3 min once a `heartbeat:dbc` has been seen; reset on any `ota:…:dbc`
/// field change) is cleared and the dashboard cut.
///
/// This is the **vehicle half** of the OTA seam the DBC's updater drives
/// (`scootie-update` OTA-10 pushes `start-dbc` / `complete-dbc` on
/// `scooter:update` and reads `vehicle.dbc-updating`).

fn vs_13(ctx: &mut Ctx) -> Result<(), Fail> {
    // One spelling, pinned to the producer: the vehicle consumes the queue the
    // DBC's updater pushes on (`scootie-update/src/bus.rs` `Q_UPDATE`), not a
    // second name invented here.
    check!(
        scootie_update::bus::Q_UPDATE == Q_UPDATE,
        "queue drift: vehicle consumes {Q_UPDATE:?}, update-service emits {:?}",
        scootie_update::bus::Q_UPDATE
    );
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_KICKSTAND, false);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    check!(state_of(client)? == "stand-by", "setup: not stand-by");

    // --- start-dbc: flag + inhibitor + rail + watchdog, no state change ------
    steps.push(
        "start-dbc latches vehicle.dbc-updating and holds the dashboard rail, with no FSM change"
            .into(),
    );
    send(client, Q_UPDATE, CMD_UPDATE_START_DBC)?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        state_of(client)? == "stand-by",
        "start-dbc must not move the FSM (no `updating` state): state={:?}",
        state_of(client)?
    );
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "vehicle.dbc-updating must be published true (the DBC boot guard reads it)"
    );
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() == Some("1"),
        "the dashboard rail must be held powered during the update"
    );
    let held = set_members(client, SET_POWER_INHIBITS)?;
    check!(
        held.iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "power:inhibits={held:?}, want the {INHIBIT_DBC_UPDATE} marker"
    );
    check!(
        svc.journal_pos("timer:dbc-watchdog=").is_some(),
        "start-dbc must arm the update watchdog"
    );

    steps.push("a manual dashboard:off is refused while the update holds the rail".into());
    send(client, Q_HARDWARE, "dashboard:off")?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() == Some("1"),
        "dashboard power must not be cut mid-update"
    );

    steps.push("complete-dbc clears the flag; in stand-by it shuts the DBC down cleanly".into());
    send(client, Q_UPDATE, CMD_UPDATE_COMPLETE_DBC)?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("false"),
        "vehicle.dbc-updating must be cleared on completion"
    );
    let held = set_members(client, SET_POWER_INHIBITS)?;
    check!(
        !held.iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "power:inhibits={held:?}, the update marker must be removed"
    );
    check!(
        state_of(client)? == "shutting-down",
        "complete-dbc in stand-by must give the DBC a clean shutdown: state={:?}",
        state_of(client)?
    );
    record_state(trace, "shutting-down");
    drive(&mut svc, &mut bus, &mut hw, &clock, 5_000);
    check!(
        state_of(client)? == "stand-by",
        "the shutdown dwell must reach stand-by"
    );

    // --- the watchdog with no heartbeat: the 15-min fallback -----------------
    steps.push("an update that goes quiet aborts after the 15-min fallback watchdog, cutting the dashboard".into());
    send(client, Q_UPDATE, CMD_UPDATE_START_DBC)?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "setup: dbc-updating not latched"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, T_DBC_WATCHDOG - 1);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "the fallback watchdog must not fire one ms early"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, 1);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("false"),
        "the fallback watchdog must clear vehicle.dbc-updating after {T_DBC_WATCHDOG} ms"
    );
    let held = set_members(client, SET_POWER_INHIBITS)?;
    check!(
        !held.iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "the watchdog must drop the update marker: {held:?}"
    );
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() != Some("0"),
        "the cut must be deferred, not immediate (scheduled 5 s out)"
    );
    drive(
        &mut svc,
        &mut bus,
        &mut hw,
        &clock,
        T_DASHBOARD_CUT_DELAY - 1,
    );
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() != Some("0"),
        "the deferred cut must not fire one ms early"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, 1);
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() == Some("0"),
        "the watchdog expiry in stand-by must cut the dashboard power {T_DASHBOARD_CUT_DELAY} ms later"
    );

    // --- a heartbeat drops the timeout to 3 min; activity resets it ----------
    steps.push(
        "a heartbeat:dbc drops the watchdog to 3 min, and any ota :dbc change resets it".into(),
    );
    send(client, Q_UPDATE, CMD_UPDATE_START_DBC)?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "setup: dbc-updating not latched"
    );
    push(client, StateKey::Ota, OTA_HEARTBEAT_DBC, "1")?;
    svc.pump(&mut bus, &mut hw);
    drive(&mut svc, &mut bus, &mut hw, &clock, 120_000);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "two minutes in, the short watchdog must not have fired"
    );
    // A status write is OTA activity: it re-arms the 3-min window.
    push(client, StateKey::Ota, OTA_STATUS_DBC, "installing")?;
    svc.pump(&mut bus, &mut hw);
    drive(&mut svc, &mut bus, &mut hw, &clock, 60_000);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("true"),
        "the status write must have reset the watchdog past its old deadline"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, 120_000);
    check!(
        veh(client, F_DBC_UPDATING)?.as_deref() == Some("false"),
        "three minutes of silence after the last :dbc change must clear the flag"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, T_DASHBOARD_CUT_DELAY);
    check!(
        last_out(dev, OUT_DASHBOARD_POWER).as_deref() == Some("0"),
        "the short watchdog expiry in stand-by must cut the dashboard power, deferred by {T_DASHBOARD_CUT_DELAY} ms"
    );
    Ok(())
}

// --------------------------------------------------------------------- plumbing

/// Read notifications until the `vehicle` topic carries an entry.
fn next_topic(client: &mut Client) -> Result<String, Fail> {
    for _ in 0..8 {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic, payload, .. } => {
                if topic == TOPIC_VEHICLE {
                    return Ok(String::from_utf8_lossy(&payload).into_owned());
                }
            }
            _ => continue,
        }
    }
    Err(Fail::new("no vehicle topic entry arrived"))
}

/// VS-22 — a `vehicle-service` restart inside the same power session resumes
/// the saved state; a saved state outside the restorable set falls back to
/// `stand-by` and `start()` still succeeds (crash-loop guard).
///
/// Three service lifetimes on one bus: the saved state is whatever the previous
/// lifetime left published as `vehicle.state`.
fn vs_22(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    set_input(devices, IN_SEATBOX_LOCK_SENSOR, false); // seatbox open
    let dev: &Devices = devices;

    steps.push("a first lifetime reaches waiting-seatbox and leaves it published".into());
    {
        let mut bus = connect(&socket)?;
        let mut svc = Service::new(ServiceConfig::default());
        let mut hw = ScriptedHw { dev };
        svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
        to_parked(&mut svc, &mut bus, &mut hw, client)?;
        push(client, StateKey::Keycard, "authentication", "1")?;
        svc.pump(&mut bus, &mut hw);
        check!(
            state_of(client)? == "waiting-seatbox",
            "setup: not waiting-seatbox"
        );
    }

    steps.push("the service restarts: the saved state is resumed, not reset to stand-by".into());
    {
        let mut bus = connect(&socket)?;
        let mut svc = Service::new(ServiceConfig::default());
        let mut hw = ScriptedHw { dev };
        svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
        let state = state_of(client)?;
        check!(
            state == "waiting-seatbox",
            "restart resumed {state:?}, want waiting-seatbox"
        );
        record_state(trace, "waiting-seatbox (restored)");
    }

    steps.push(
        "a saved state outside the restorable set is refused into stand-by, and start survives"
            .into(),
    );
    push(client, StateKey::Vehicle, "state", "not-a-state")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    let state = state_of(client)?;
    check!(
        state == "stand-by",
        "an unrestorable saved state must be refused into stand-by, got {state:?}"
    );
    record_state(trace, "stand-by (refused restore)");
    Ok(())
}

/// Drain exactly `n` topic notifications as trace `Publish` events. The
/// scenario subscribes to only the two topics it asserts, so every queued
/// notification is one of them.
fn read_published(client: &mut Client, n: usize) -> Result<Vec<TraceEvent>, Fail> {
    let mut out = Vec::new();
    for _ in 0..n {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic, payload, .. } => out.push(TraceEvent::Publish {
                channel: topic,
                payload: String::from_utf8_lossy(&payload).into_owned(),
            }),
            other => return Err(Fail::new(format!("unexpected notification {other:?}"))),
        }
    }
    Ok(out)
}

fn publish(channel: &str, payload: &str) -> TraceEvent {
    TraceEvent::Publish {
        channel: channel.to_string(),
        payload: payload.to_string(),
    }
}

/// VS-23 — the physical input path. Each `Service::input` edge is what the
/// real backend's `BoardHardware::poll_inputs` hands the binary (that unit
/// path is covered in `scootie-vehicle/src/hw/mod.rs`; the harness cannot open
/// `/dev/input`). A brake tap in `parked` must publish the button and gesture
/// topics in order and update `vehicle.brake:*`; the kickstand edge
/// must drive the FSM (`parked` → `ready-to-drive` → park after the debounce).
fn vs_23(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    check!(state_of(client)? == "parked", "setup: not parked");
    record_state(trace, "parked");

    client
        .topic_subscribe(TOPIC_BUTTONS, 0)
        .map_err(|e| Fail::new(format!("subscribe {TOPIC_BUTTONS}: {e}")))?;
    client
        .topic_subscribe(TOPIC_INPUT_EVENTS, 0)
        .map_err(|e| Fail::new(format!("subscribe {TOPIC_INPUT_EVENTS}: {e}")))?;

    steps.push("brake tap in parked: gesture + button topic edges, vehicle level, cue 4".into());
    set_input(dev, IN_BRAKE_LEFT, true);
    svc.input(IN_BRAKE_LEFT, true, &mut bus, &mut hw);
    let press = read_published(client, 2)?;
    check!(
        press
            == [
                publish(TOPIC_INPUT_EVENTS, "brake:left:press"),
                publish(TOPIC_BUTTONS, "brake:left:on"),
            ],
        "press publications were {press:?}"
    );
    check!(
        cue_count(dev, CUE_BRAKE_OFF_TO_ON) == 1,
        "brake-on cue count != 1"
    );
    check!(
        veh(client, "brake:left")?.as_deref() == Some("on"),
        "vehicle.brake:left did not follow the physical edge"
    );
    check!(
        last_out(dev, OUT_ENGINE_BRAKE).as_deref() == Some("1"),
        "engine brake must stay engaged in parked"
    );
    trace.push(publish(TOPIC_INPUT_EVENTS, "brake:left:press"));
    trace.push(publish(TOPIC_BUTTONS, "brake:left:on"));

    steps.push("release: release + synthesized tap, button off, cue 5".into());
    set_input(dev, IN_BRAKE_LEFT, false);
    svc.input(IN_BRAKE_LEFT, false, &mut bus, &mut hw);
    let release = read_published(client, 3)?;
    check!(
        release
            == [
                publish(TOPIC_INPUT_EVENTS, "brake:left:release"),
                publish(TOPIC_INPUT_EVENTS, "brake:left:tap"),
                publish(TOPIC_BUTTONS, "brake:left:off"),
            ],
        "release publications were {release:?}"
    );
    check!(
        cue_count(dev, CUE_BRAKE_ON_TO_OFF) == 1,
        "brake-off cue count != 1"
    );
    check!(
        veh(client, "brake:left")?.as_deref() == Some("off"),
        "vehicle.brake:left did not clear"
    );
    for event in release {
        trace.push(event);
    }

    steps.push("kickstand up in parked publishes the level and arms drive readiness".into());
    set_input(dev, IN_KICKSTAND, false);
    svc.input(IN_KICKSTAND, false, &mut bus, &mut hw);
    check!(
        veh(client, "kickstand")?.as_deref() == Some("up"),
        "vehicle.kickstand did not follow the physical edge"
    );
    push(client, StateKey::Dashboard, "ready", "true")?;
    svc.pump(&mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "kickstand-up + ready dashboard did not drive"
    );
    record_state(trace, "ready-to-drive");

    steps.push("kickstand down in drive is deferred, then parks".into());
    set_input(dev, IN_KICKSTAND, true);
    svc.input(IN_KICKSTAND, true, &mut bus, &mut hw);
    check!(
        state_of(client)? == "ready-to-drive",
        "kickstand-down must be held by the 1 s park debounce"
    );
    check!(
        veh(client, "kickstand")?.as_deref() == Some("down"),
        "vehicle.kickstand did not publish down"
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, T_PARK_DEBOUNCE);
    check!(
        state_of(client)? == "parked",
        "debounce expiry did not park"
    );
    record_state(trace, "parked");
    Ok(())
}

/// VS-24 — DBC blinker LED mirror. With `scooter.dbc-blinker-led=enabled` the
/// service samples the active blinker at 33 ms on the 800 ms cycle, writes only
/// on a brightness change, uses `blinker_red` for the hazard pair, and writes a
/// single 0 when the run stops. With the setting absent it writes nothing.
fn vs_24(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    defaults(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    svc.start(&mut bus, &mut hw).map_err(Fail::new)?;
    to_parked(&mut svc, &mut bus, &mut hw, client)?;
    record_state(trace, "parked");

    steps.push("setting absent: the blinker runs but the DBC mirror writes nothing".into());
    set_input(dev, IN_BLINKER_RIGHT, true);
    svc.input(IN_BLINKER_RIGHT, true, &mut bus, &mut hw);
    drive(&mut svc, &mut bus, &mut hw, &clock, 200);
    check!(
        dbc_actions(dev).is_empty(),
        "disabled setting produced DBC writes: {:?}",
        dbc_actions(dev)
    );
    send(client, Q_BLINKER, "off")?;
    svc.drain_commands(&mut bus, &mut hw);
    check!(
        dbc_actions(dev).is_empty(),
        "stop with the setting off wrote"
    );
    // Release the switch too: the queue command stops the cue, but the level is
    // still asserted on the input line.
    set_input(dev, IN_BLINKER_RIGHT, false);
    svc.input(IN_BLINKER_RIGHT, false, &mut bus, &mut hw);
    check!(dbc_actions(dev).is_empty(), "released disabled run wrote");

    steps.push("enabled: left blinker mirrors the square envelope at 33 ms".into());
    push(client, StateKey::Settings, S_DBC_BLINKER_LED, "enabled")?;
    svc.pump(&mut bus, &mut hw);
    set_input(dev, IN_BLINKER_LEFT, true);
    svc.input(IN_BLINKER_LEFT, true, &mut bus, &mut hw);
    check!(
        dbc_actions(dev) == ["blinker_green:255"],
        "first sample was {:?}",
        dbc_actions(dev)
    );
    // 12 samples through cycle position 396 are all still in the first half;
    // only the sample at 429 changes (square fallback -> 0).
    drive(&mut svc, &mut bus, &mut hw, &clock, 396);
    check!(
        dbc_actions(dev) == ["blinker_green:255"],
        "unchanged samples wrote: {:?}",
        dbc_actions(dev)
    );
    drive(&mut svc, &mut bus, &mut hw, &clock, 33);
    check!(
        dbc_actions(dev) == ["blinker_green:255", "blinker_green:0"],
        "second-half sample was {:?}",
        dbc_actions(dev)
    );
    // The 800 ms cue replay re-anchors the cycle; the next 33 ms sample is the
    // first-half full-brightness value again.
    drive(&mut svc, &mut bus, &mut hw, &clock, 404);
    check!(
        dbc_actions(dev) == ["blinker_green:255", "blinker_green:0", "blinker_green:255"],
        "cycle replay was {:?}",
        dbc_actions(dev)
    );

    steps.push("hazard: both sides use blinker_red".into());
    set_input(dev, IN_BLINKER_RIGHT, true);
    svc.input(IN_BLINKER_RIGHT, true, &mut bus, &mut hw);
    check!(
        dbc_actions(dev).last().map(String::as_str) == Some("blinker_red:255"),
        "hazard mirror was {:?}",
        dbc_actions(dev)
    );

    steps.push("stop writes one 0 for the run".into());
    let before = dbc_actions(dev).len();
    send(client, Q_BLINKER, "off")?;
    svc.drain_commands(&mut bus, &mut hw);
    let after = dbc_actions(dev);
    check!(
        after.len() == before + 1 && after.last().map(String::as_str) == Some("blinker_red:0"),
        "stop records were {:?}",
        after
    );
    Ok(())
}

fn dbc_actions(dev: &Devices) -> Vec<String> {
    actions(dev, "dbc_led")
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "VS-01",
        title: "cold boot: vehicle.state = stand-by, initial sensor states published",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_01,
    },
    Scenario {
        id: "VS-02",
        title: "unlock with a ready dashboard and kickstand up -> ready-to-drive; GPIO before publish",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_02,
    },
    Scenario {
        id: "VS-03",
        title: "unlock without drive readiness -> parked",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_03,
    },
    Scenario {
        id: "VS-04",
        title: "kickstand down in ready-to-drive parks after the 1 s debounce",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_04,
    },
    Scenario {
        id: "VS-05",
        title: "parked + kickstand up + conditions -> ready-to-drive",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_05,
    },
    Scenario {
        id: "VS-06",
        title: "parked, dashboard dark, kickstand up, both brakes: seatbox button -> ready-to-drive",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_06,
    },
    Scenario {
        id: "VS-07",
        title: "parked + keycard auth while not activating -> waiting-seatbox",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_07,
    },
    Scenario {
        id: "VS-08",
        title: "waiting-seatbox + the seatbox closes -> shutting-down (the wait proceeds with the lock)",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_08,
    },
    Scenario {
        id: "VS-09",
        title: "lock -> shutting-down -> stand-by after the shutdown dwell",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_09,
    },
    Scenario {
        id: "VS-10",
        title: "hop-on engage / engage-learning / release",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_10,
    },
    Scenario {
        id: "VS-11",
        title: "auto-standby inside the hop-on family -> shutting-down",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || {
            "[scooter]\nauto-standby-seconds = 2\nonboarding-completed = true\n".to_string()
        },
        run: vs_11,
    },
    Scenario {
        id: "VS-12",
        title: "force-lock: graceful shutdown without the handlebar lock",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_12,
    },
    Scenario {
        id: "VS-13",
        title: "DBC update: start-dbc latches vehicle.dbc-updating + watchdog (no FSM state); complete-dbc clears it (stand-by -> shutting-down); the 15/3-min watchdog cuts the dashboard",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_13,
    },
    Scenario {
        id: "VS-14",
        title: "three keycard taps with a brake held -> stand-by without the handlebar lock",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_14,
    },
    Scenario {
        id: "VS-15",
        title: "hop-on family gates physical inputs; learning plays no cue",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_15,
    },
    Scenario {
        id: "VS-16",
        title: "both brakes held in parked: silent 15 s hold -> waiting-hibernation; release + 30 s window -> parked",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_16,
    },
    Scenario {
        id: "VS-17",
        title: "scooter.brake-hibernation gates entry, not cancel: a mid-hold disable still cancels on release",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_17,
    },
    Scenario {
        id: "VS-18",
        title: "seatbox open: 200 ms solenoid pulse, seatbox:opened published",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_18,
    },
    Scenario {
        id: "VS-19",
        title: "brake levers in drive: engine brake follows, cues 4/5, brake:left/right",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_19,
    },
    Scenario {
        id: "VS-20",
        title: "blinker switch: 800 ms cycle, cues 9-12, blinker:state + start_nanos",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_20,
    },
    Scenario {
        id: "VS-21",
        title: "park debounce suppresses a spurious park, then parks",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_21,
    },
    Scenario {
        id: "VS-22",
        title: "a service restart resumes the saved state; an unrestorable one is refused without failing start",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_22,
    },
    Scenario {
        id: "VS-23",
        title: "physical input path: a brake tap publishes buttons/input-events + vehicle level; kickstand edge drives the FSM",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_23,
    },
    Scenario {
        id: "VS-24",
        title: "DBC blinker mirror: 33 ms sampling, change-only writes, hazard colour, one 0 on stop, silent when disabled",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: vs_24,
    },
    Scenario {
        id: "BOT-03",
        title: "ready-to-drive requires dashboard ready; GPIO before the state publish",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: bot_03,
    },
];
