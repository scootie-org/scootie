//! AL-01…AL-12 — the alarm service.
//!
//! The unit under test is `scootie_alarm::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client) and the harness
//! virtual clock standing in for time — so
//! the 5 s arm delay, the 750 ms L1 grace, the L1/L2 cooldowns and the 400 ms
//! horn cadence are exercised without a single wall-clock sleep.
//!
//! The **vehicle-queue coupling is asserted end to end**: the alarm's horn and
//! hazard cues are read back out of `scooter:horn` / `scooter:blinker` — the
//! queues `scootie-vehicle` drains — and the re-hibernation request out of
//! `scooter:power`. Nothing is mocked: the service is its own code, the bus is a
//! real process, and the suspend-gating `motion.prepare-hibernation` call is
//! answered by a real bus client standing in for motion-service.
//!
//! The physical half — whether the relay actually sounds the horn — is the H3
//! row set in `HARDWARE-CHECKLIST.md`, deferred.

use std::thread;

use scootie_alarm::{Service, ServiceConfig, State};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::state_keys_capnp::StateKey;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;
use crate::Clock;


const Q_HORN: &str = "scooter:horn";
const Q_BLINKER: &str = "scooter:blinker";
const Q_ALARM: &str = "scooter:alarm";
const Q_POWER: &str = "scooter:power";
const T_INTERRUPT: &str = "motion:interrupt";
const T_VEHICLE: &str = "vehicle";
const TOPIC_MAX_LEN: u32 = 32;
const SET_POWER_INHIBITS: &str = "power:inhibits";
const INHIBIT_ALARM: &str = "scootie-alarm";
const RPC_PREPARE_HIBERNATION: &str = "motion.prepare-hibernation";

// ------------------------------------------------------------------ scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn bus_field(client: &mut Client, key: StateKey, field: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(field).map(|v| v.to_string()))
}

fn push_vehicle(client: &mut Client, field: &str, value: &str) -> Result<(), Fail> {
    client
        .state_push(StateKey::Vehicle, &[(field.to_string(), scootie_bus::broker::Val::Text(value.to_string()))])
        .map_err(|e| Fail::new(format!("push vehicle.{field}={value}: {e}")))?;
    Ok(())
}

fn push_settings(client: &mut Client, field: &str, value: &str) -> Result<(), Fail> {
    client
        .state_push(StateKey::Settings, &[(field.to_string(), scootie_bus::broker::Val::Text(value.to_string()))])
        .map_err(|e| Fail::new(format!("push settings.{field}={value}: {e}")))?;
    Ok(())
}

fn push_pm(client: &mut Client, state: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), scootie_bus::broker::Val::Text(state.to_string()))],
        )
        .map_err(|e| Fail::new(format!("push power-manager.state={state}: {e}")))?;
    Ok(())
}

/// A blocking `queue_receive` drains every item; a `1 ms` deadline makes the
/// empty case return promptly, the same `NONBLOCKING_MS` the services use.
fn drain_queue(client: &mut Client, q: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    loop {
        match client
            .queue_receive(q, 1)
            .map_err(|e| Fail::new(format!("queue_receive {q}: {e}")))?
        {
            Some(p) => out.push(String::from_utf8_lossy(&p).into_owned()),
            None => break,
        }
    }
    Ok(out)
}

fn send_command(client: &mut Client, cmd: &str) -> Result<(), Fail> {
    client
        .queue_send(Q_ALARM, cmd.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send scooter:alarm {cmd}: {e}")))
}

/// One non-blocking pass plus the clock advance (`pump` before `advance_to`, so
/// a write made just before the step lands in this step's window).
fn drive(svc: &mut Service, bus: &mut Client, clock: &Clock, ms: u64) {
    svc.pump(bus);
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus);
}

/// Publish a `motion:interrupt` envelope and deliver it through the bus.
fn motion_edge(
    svc: &mut Service,
    bus: &mut Client,
    client: &mut Client,
) -> Result<(), Fail> {
    client
        .topic_publish(
            T_INTERRUPT,
            br#"{"type":"edge","engine":"any-motion","timestamp":1}"#,
            TOPIC_MAX_LEN,
        )
        .map_err(|e| Fail::new(format!("publish motion:interrupt: {e}")))?;
    svc.read_once(bus)
        .map_err(|e| Fail::new(format!("read motion:interrupt: {e}")))?;
    Ok(())
}

/// Publish the authorized `seatbox:opened` edge on the `vehicle` topic.
fn authorized_seatbox(
    svc: &mut Service,
    bus: &mut Client,
    client: &mut Client,
) -> Result<(), Fail> {
    client
        .topic_publish(T_VEHICLE, b"seatbox:opened", TOPIC_MAX_LEN)
        .map_err(|e| Fail::new(format!("publish vehicle seatbox:opened: {e}")))?;
    svc.read_once(bus)
        .map_err(|e| Fail::new(format!("read vehicle seatbox:opened: {e}")))?;
    Ok(())
}

fn inhibitor_held(client: &mut Client) -> Result<bool, Fail> {
    client
        .set_has(SET_POWER_INHIBITS, INHIBIT_ALARM)
        .map_err(|e| Fail::new(format!("set_has power:inhibits: {e}")))
}

fn suspend_hold_held(client: &mut Client) -> Result<bool, Fail> {
    client
        .set_has(SET_POWER_INHIBITS, "scootie-alarm-motion")
        .map_err(|e| Fail::new(format!("set_has power:inhibits suspend-only: {e}")))
}

/// Does pm's blocker reconciliation hold `target`? (The real `scootie-pm`
/// classifier, read off the live set — not a re-implementation.)
fn blocks(client: &mut Client, target: &str) -> Result<bool, Fail> {
    let members = client
        .set_all(SET_POWER_INHIBITS)
        .map_err(|e| Fail::new(format!("set_all power:inhibits: {e}")))?;
    Ok(scootie_pm::inhibitor::has_blocking(
        &scootie_pm::inhibitor::decode(&members),
        target,
    ))
}

fn note_status(trace: &mut crate::trace::Trace, status: &str) {
    trace.push(TraceEvent::StateSet {
        key: "alarm".to_string(),
        field: "status".to_string(),
        value: status.to_string(),
    });
}

/// Serve `replies` `motion.prepare-hibernation` invokes on a real bus client —
/// motion-service's half of the AL-07 handshake. Registration happens before the
/// thread starts, so the service's call cannot race an unregistered method.
struct MotionStub {
    handle: thread::JoinHandle<Result<Vec<String>, String>>,
}

impl MotionStub {
    fn spawn(socket: &std::path::Path, replies: Vec<&'static str>) -> Result<MotionStub, Fail> {
        let mut c = connect(socket)?;
        c.rpc_register(RPC_PREPARE_HIBERNATION)
            .map_err(|e| Fail::new(format!("rpc_register {RPC_PREPARE_HIBERNATION}: {e}")))?;
        let handle = thread::spawn(move || -> Result<Vec<String>, String> {
            let mut seen = Vec::new();
            for reply in replies {
                let (call_id, method, payload) = loop {
                    match c.read()? {
                        Inbound::Invoke(i) => break (i.call_id, i.method, i.payload),
                        Inbound::Notification(_) => continue,
                        Inbound::Response(_) => return Err("unexpected response".to_string()),
                    }
                };
                seen.push(format!("{method}:{}", String::from_utf8_lossy(&payload)));
                c.rpc_reply(call_id, reply.as_bytes(), "")?;
            }
            Ok(seen)
        });
        Ok(MotionStub { handle })
    }

    fn join(self) -> Result<Vec<String>, Fail> {
        self.handle
            .join()
            .map_err(|_| Fail::new("motion stub panicked"))?
            .map_err(|e| Fail::new(format!("motion stub: {e}")))
    }
}

// ---------------------------------------------------------------------- AL-01

/// AL-01 — alarm enabled, vehicle → `stand-by`: `delay-armed` (5 s) → `armed`,
/// `alarm.status` published at each step.
fn al_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);

    steps.push("armed precondition: vehicle is not in stand-by, alarm enabled".into());
    check!(
        svc.status() == "disarmed",
        "startup status={}, want disarmed",
        svc.status()
    );
    note_status(trace, svc.status());

    steps.push("vehicle → stand-by: the 5 s arm delay starts".into());
    push_vehicle(client, "state", "stand-by")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(
        svc.status() == "delay-armed",
        "after stand-by status={}, want delay-armed",
        svc.status()
    );
    let published = bus_field(client, StateKey::Alarm, "status")?;
    check!(
        published.as_deref() == Some("delay-armed"),
        "alarm.status published={published:?}, want delay-armed"
    );
    note_status(trace, svc.status());

    steps.push("the 5 s delay elapses → armed".into());
    drive(&mut svc, &mut bus, &clock, 5000);
    check!(svc.state() == State::Armed, "state={:?}, want armed", svc.state());
    check!(svc.status() == "armed", "status={}, want armed", svc.status());
    check!(
        bus_field(client, StateKey::Alarm, "status")?.as_deref() == Some("armed"),
        "alarm.status not armed after the delay"
    );
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-02

/// AL-02 — alarm enabled with the vehicle already in `stand-by` at startup: the
/// delay is skipped and the alarm arms straight away.
fn al_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    steps.push("precondition: vehicle already in stand-by before startup".into());
    push_vehicle(client, "state", "stand-by")?;

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);

    check!(svc.state() == State::Armed, "state={:?}, want armed", svc.state());
    check!(svc.status() == "armed", "status={}, want armed", svc.status());
    check!(
        !svc.journal().iter().any(|l| l.contains("status:delay-armed")),
        "the startup path went through delay-armed: {:?}",
        svc.journal()
    );
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-03

/// AL-03 — `armed` + a `motion:interrupt` edge: `trigger_level_1_wait` with one
/// hazard blink, the cooldown → `trigger_level_1`, further motion →
/// `trigger_level_2` (horn + hazards) and the episode terminates at the cycle
/// bound.
fn al_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("motion edge → trigger_level_1_wait".into());
    motion_edge(&mut svc, &mut bus, client)?;
    check!(
        svc.state() == State::TriggerLevel1Wait,
        "state={:?}, want trigger_level_1_wait",
        svc.state()
    );
    check!(svc.status() == "level-1-triggered", "status={}", svc.status());
    note_status(trace, svc.status());

    steps.push("the 750 ms keycard grace elapses: hazards blink once".into());
    drive(&mut svc, &mut bus, &clock, 750);
    let blink = drain_queue(client, Q_BLINKER)?;
    check!(
        blink.first().map(String::as_str) == Some("both"),
        "L1 hazard cue on scooter:blinker={blink:?}, want a leading \"both\""
    );
    for v in &blink {
        trace.push(TraceEvent::QueuePush {
            queue: Q_BLINKER.to_string(),
            payload: v.clone(),
        });
    }

    steps.push("the L1 cooldown elapses → trigger_level_1 (5 s verify window)".into());
    drive(&mut svc, &mut bus, &clock, 15_000 - 750);
    check!(
        svc.state() == State::TriggerLevel1,
        "state={:?}, want trigger_level_1",
        svc.state()
    );
    note_status(trace, svc.status());

    steps.push("further motion during the verify window → trigger_level_2".into());
    motion_edge(&mut svc, &mut bus, client)?;
    check!(
        svc.state() == State::TriggerLevel2,
        "state={:?}, want trigger_level_2",
        svc.state()
    );
    check!(svc.status() == "level-2-triggered", "status={}", svc.status());
    let blink = drain_queue(client, Q_BLINKER)?;
    check!(
        blink.iter().any(|v| v == "both"),
        "L2 hazards not requested on scooter:blinker: {blink:?}"
    );
    check!(
        bus_field(client, StateKey::Alarm, "alarm-active")?.as_deref() == Some("true"),
        "alarm-active not published true in L2"
    );
    note_status(trace, svc.status());

    steps.push("the horn cadence sounds on scooter:horn".into());
    drive(&mut svc, &mut bus, &clock, 400);
    let horn = drain_queue(client, Q_HORN)?;
    check!(
        horn.iter().any(|v| v == "on"),
        "no horn pulse on scooter:horn in L2: {horn:?}"
    );
    trace.push(TraceEvent::QueuePush {
        queue: Q_HORN.to_string(),
        payload: "on".to_string(),
    });

    steps.push("repeated tamper cycles the L2 episode, then it disarms at the bound".into());
    let mut cycles = 0u32;
    while svc.state() != State::Disarmed && cycles < 12 {
        drive(&mut svc, &mut bus, &clock, 50_000);
        if svc.state() == State::WaitingMovement {
            motion_edge(&mut svc, &mut bus, client)?;
        }
        cycles += 1;
    }
    check!(
        svc.state() == State::Disarmed,
        "the L2 episode never terminated (cycles={cycles})"
    );
    // Pin the expected bound independently rather than importing the service's
    // own constant.
    const LEVEL2_CYCLE_LIMIT: u32 = 6;
    check!(
        cycles == LEVEL2_CYCLE_LIMIT,
        "the L2 episode ran {cycles} tamper cycles, want exactly {LEVEL2_CYCLE_LIMIT}"
    );
    check!(!svc.alarm_active(), "the alarm was left sounding after the bound");
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-04

/// AL-04 — hair trigger on: a first motion edge gives a short horn pulse; the
/// pulse is skipped when the edge is a `wake-hibernation`.
fn al_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    steps.push("hair trigger on: armed + motion → short horn pulse after the grace".into());
    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    motion_edge(&mut svc, &mut bus, client)?;
    drive(&mut svc, &mut bus, &clock, 750);
    check!(
        svc.alarm_active(),
        "hair trigger did not start the alarm after the grace"
    );
    drive(&mut svc, &mut bus, &clock, 400);
    let horn = drain_queue(client, Q_HORN)?;
    check!(
        horn.iter().any(|v| v == "on"),
        "no hair-trigger horn pulse on scooter:horn: {horn:?}"
    );
    trace.push(TraceEvent::QueuePush {
        queue: Q_HORN.to_string(),
        payload: "on".to_string(),
    });
    drive(&mut svc, &mut bus, &clock, 3_000);
    check!(!svc.alarm_active(), "the short alarm did not stop");
    // Clear the first alarm's cadence so the wake-edge check sees only its own.
    let _ = drain_queue(client, Q_HORN)?;
    let _ = drain_queue(client, Q_BLINKER)?;

    steps.push("a wake-hibernation edge skips the hair trigger (AL-08 edge form)".into());
    client
        .state_push(
            StateKey::Motion,
            &[("wake-cause".to_string(), scootie_bus::broker::Val::Text("0".to_string()))],
        )
        .map_err(|e| Fail::new(format!("stamp wake-cause: {e}")))?;
    let mut bus2 = connect(&socket)?;
    let mut svc2 = Service::new(ServiceConfig::default());
    svc2.start(&mut bus2, 0, 0).map_err(Fail::new)?;
    svc2.subscribe(&mut bus2).map_err(Fail::new)?;
    drive(&mut svc2, &mut bus2, &clock, 0);
    check!(
        svc2.state() == State::TriggerLevel1Wait,
        "wake startup state={:?}, want trigger_level_1_wait",
        svc2.state()
    );
    drive(&mut svc2, &mut bus2, &clock, 750);
    let blink = drain_queue(client, Q_BLINKER)?;
    check!(
        blink.iter().any(|v| v == "both"),
        "the wake edge did not blink the hazards: {blink:?}"
    );
    check!(
        !svc2.alarm_active(),
        "the hair trigger sounded on a wake-hibernation edge"
    );
    let horn = drain_queue(client, Q_HORN)?;
    check!(
        !horn.iter().any(|v| v == "on"),
        "a horn pulse was sent on a wake-hibernation edge: {horn:?}"
    );
    note_status(trace, svc2.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-05

/// AL-05 — leaving `stand-by` disarms; `scooter:alarm disarm` re-arms on the
/// next stand-by, and `disable` persists.
fn al_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("the vehicle leaves stand-by (unlock) → disarmed".into());
    push_vehicle(client, "state", "ready-to-drive")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Disarmed, "state={:?}", svc.state());
    note_status(trace, svc.status());

    steps.push("scooter:alarm disarm → runtime disarm; re-arms on the next stand-by".into());
    send_command(client, "disarm")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Disarmed, "disarm changed state to {:?}", svc.state());
    push_vehicle(client, "state", "parked")?;
    drive(&mut svc, &mut bus, &clock, 0);
    push_vehicle(client, "state", "stand-by")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(
        svc.state() == State::DelayArmed,
        "state after re-stand-by={:?}, want delay_armed",
        svc.state()
    );
    drive(&mut svc, &mut bus, &clock, 5000);
    check!(svc.state() == State::Armed, "re-arm did not complete: {:?}", svc.state());
    note_status(trace, svc.status());

    steps.push("scooter:alarm disable → disabled, and it persists".into());
    send_command(client, "disable")?;
    drive(&mut svc, &mut bus, &clock, 0);
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::WaitingEnabled, "state={:?}", svc.state());
    let persisted = bus_field(client, StateKey::Settings, "alarm.enabled")?;
    check!(
        persisted.as_deref() == Some("false"),
        "alarm.enabled persisted={persisted:?}, want false"
    );
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-06

/// AL-06 — an authorized seatbox opening while armed enters the transient
/// `seatbox_access` state and holds the suspend inhibitor for the opening.
fn al_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("authorized seatbox:opened while armed → seatbox_access".into());
    authorized_seatbox(&mut svc, &mut bus, client)?;
    check!(
        svc.state() == State::SeatboxAccess,
        "state={:?}, want seatbox_access",
        svc.state()
    );
    check!(svc.status() == "seatbox-access", "status={}", svc.status());
    check!(
        inhibitor_held(client)?,
        "the suspend inhibitor was not held during the authorized opening"
    );
    note_status(trace, svc.status());

    steps.push("the seatbox closes → back to the arm delay".into());
    push_vehicle(client, "seatbox:lock", "closed")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(
        svc.state() == State::DelayArmed,
        "state={:?}, want delay_armed",
        svc.state()
    );
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-07

/// AL-07 — `armed` + `power-manager.state` → `hibernating-imminent`: the
/// synchronous `motion.prepare-hibernation` handshake. Success lets pm proceed;
/// a `programmed:false` (the uninitialised-BMX055 case, MOT-07) takes a
/// persistent power inhibitor until a retry confirms the chip is programmed.
fn al_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    // First round: motion programs the profile, so pm may proceed.
    let stub = MotionStub::spawn(
        &socket,
        vec![r#"{"programmed":true,"profile":"armed-hibernation"}"#],
    )?;
    steps.push("power-manager.state → hibernating-imminent: the call goes out".into());
    push_pm(client, "hibernating-imminent")?;
    drive(&mut svc, &mut bus, &clock, 0);
    let seen = stub.join()?;
    check!(
        seen == vec![
            format!("{RPC_PREPARE_HIBERNATION}:{{\"profile\":\"armed-hibernation\"}}")
        ],
        "motion-service saw {seen:?}"
    );
    check!(
        !inhibitor_held(client)?,
        "a confirmed handshake must not hold the suspend inhibitor"
    );
    note_status(trace, svc.status());

    // A failed handshake blocks low power until a real successful retry.
    let stub = MotionStub::spawn(
        &socket, vec![r#"{"programmed":false,"profile":"armed-hibernation"}"#],
    )?;
    steps.push("failed IMU preparation blocks suspend and hibernation".into());
    push_pm(client, "running")?;
    drive(&mut svc, &mut bus, &clock, 0);
    push_pm(client, "hibernating-imminent")?;
    drive(&mut svc, &mut bus, &clock, 0);
    let _ = stub.join()?;
    check!(suspend_hold_held(client)?, "failed preparation did not retain inhibitor");
    check!(blocks(client, "suspend")? && blocks(client, "hibernate")?, "unknown wake readiness allowed sleep");
    drive(&mut svc, &mut bus, &clock, 30_000);
    check!(suspend_hold_held(client)?, "time alone released unverified wake protection");
    let stub = MotionStub::spawn(
        &socket, vec![r#"{"programmed":true,"profile":"armed-hibernation"}"#],
    )?;
    drive(&mut svc, &mut bus, &clock, 5_000);
    let _ = stub.join()?;
    check!(!suspend_hold_held(client)?, "successful retry did not release inhibitor");
    steps.push("only confirmed preparation releases the hold".into());

    Ok(())
}

// ---------------------------------------------------------------------- AL-08

/// AL-08 — a fresh `motion.wake-cause` at startup consumes the stamp
/// (HGET+HDEL) and enters `trigger_level_1_wait` directly; the hair trigger is
/// skipped; after the episode rearms the alarm asks pm to re-hibernate on
/// `scooter:power` once the wake cooldown elapses. A stale stamp is ignored.
fn al_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    steps.push("a fresh wake-cause + stand-by at startup arms into L1 wait".into());
    push_vehicle(client, "state", "stand-by")?;
    client
        .state_push(
            StateKey::Motion,
            &[("wake-cause".to_string(), scootie_bus::broker::Val::Text("0".to_string()))],
        )
        .map_err(|e| Fail::new(format!("stamp wake-cause: {e}")))?;

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(
        svc.state() == State::TriggerLevel1Wait,
        "startup state={:?}, want trigger_level_1_wait",
        svc.state()
    );
    check!(svc.status() == "level-1-triggered", "status={}", svc.status());
    check!(
        bus_field(client, StateKey::Motion, "wake-cause")?.is_none(),
        "the wake-cause stamp was not consumed (HGET+HDEL)"
    );

    steps.push("the hair trigger is skipped on the wake edge".into());
    drive(&mut svc, &mut bus, &clock, 750);
    check!(!svc.alarm_active(), "the hair trigger sounded on the wake edge");
    let horn = drain_queue(client, Q_HORN)?;
    check!(
        !horn.iter().any(|v| v == "on"),
        "a horn pulse was sent on the wake edge: {horn:?}"
    );
    note_status(trace, svc.status());

    steps.push("no further tamper: the episode rearms, then re-hibernates after the wake cooldown".into());
    // TriggerLevel1Wait → (L1 cooldown) TriggerLevel1 → (L1 check) DelayArmed →
    // (arm delay) Armed; then the `HIBERNATE_AFTER_WAKE` timer (5 min,
    // `fsm.rs` `HIBERNATE_AFTER_WAKE_MS`) fires with `wake_from_hibernation`
    // still set and the alarm asks pm to re-hibernate. Read the request back out
    // of the `scooter:power` queue rather than out of the SUT's own state.
    drive(&mut svc, &mut bus, &clock, 6 * 60 * 1_000);
    check!(svc.state() == State::Armed, "state={:?}, want armed", svc.state());
    let power = drain_queue(client, Q_POWER)?;
    check!(
        power.iter().any(|v| v == "hibernate-manual"),
        "no re-hibernation request on scooter:power after the wake cooldown: {power:?}"
    );

    steps.push("a stale wake-cause (older than 30 s) does not arm into L1 wait".into());
    push_vehicle(client, "state", "stand-by")?;
    client
        .state_push(
            StateKey::Motion,
            &[("wake-cause".to_string(), scootie_bus::broker::Val::Text("1".to_string()))],
        )
        .map_err(|e| Fail::new(format!("stamp stale wake-cause: {e}")))?;
    let mut bus2 = connect(&socket)?;
    let mut svc2 = Service::new(ServiceConfig::default());
    // wall clock 60 s past the stamp: outside the 30 s freshness window.
    svc2.start(&mut bus2, 0, 60_000).map_err(Fail::new)?;
    svc2.subscribe(&mut bus2).map_err(Fail::new)?;
    drive(&mut svc2, &mut bus2, &clock, 0);
    check!(
        svc2.state() == State::Armed,
        "stale wake-cause state={:?}, want armed",
        svc2.state()
    );
    Ok(())
}

// ---------------------------------------------------------------------- AL-09

/// AL-09 — the suspend inhibitor is held in `delay_armed`, `trigger_level_1*`,
/// `waiting_movement` and `seatbox_access`, and **not** in `armed`.
fn al_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("armed: hibernation is allowed, so the inhibitor is not held".into());
    check!(!inhibitor_held(client)?, "the inhibitor is held in armed");

    steps.push("leaving stand-by disarms (no inhibitor)".into());
    push_vehicle(client, "state", "parked")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Disarmed, "state={:?}", svc.state());
    check!(!inhibitor_held(client)?, "the inhibitor is held in disarmed");

    steps.push("back to stand-by → delay_armed holds the inhibitor".into());
    push_vehicle(client, "state", "stand-by")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::DelayArmed, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in delay_armed");

    steps.push("armed releases it again".into());
    drive(&mut svc, &mut bus, &clock, 5000);
    check!(svc.state() == State::Armed, "state={:?}", svc.state());
    check!(!inhibitor_held(client)?, "the inhibitor is still held in armed");

    steps.push("trigger_level_1_wait and trigger_level_1 hold it".into());
    motion_edge(&mut svc, &mut bus, client)?;
    check!(svc.state() == State::TriggerLevel1Wait, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in trigger_level_1_wait");
    drive(&mut svc, &mut bus, &clock, 15_000);
    check!(svc.state() == State::TriggerLevel1, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in trigger_level_1");

    steps.push("trigger_level_2 and waiting_movement hold it".into());
    motion_edge(&mut svc, &mut bus, client)?;
    check!(svc.state() == State::TriggerLevel2, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in trigger_level_2");
    drive(&mut svc, &mut bus, &clock, 50_000);
    check!(svc.state() == State::WaitingMovement, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in waiting_movement");
    steps.push("waiting_movement → delay_armed (held) → armed (released)".into());
    drive(&mut svc, &mut bus, &clock, 50_000);
    check!(svc.state() == State::DelayArmed, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in delay_armed");
    drive(&mut svc, &mut bus, &clock, 5_000);
    check!(svc.state() == State::Armed, "state={:?}", svc.state());
    check!(!inhibitor_held(client)?, "the inhibitor is held in armed");

    steps.push("seatbox_access holds it too".into());
    authorized_seatbox(&mut svc, &mut bus, client)?;
    check!(svc.state() == State::SeatboxAccess, "state={:?}", svc.state());
    check!(inhibitor_held(client)?, "the inhibitor is not held in seatbox_access");
    Ok(())
}

// ---------------------------------------------------------------------- AL-10

/// AL-10 — `LPUSH scooter:alarm start:10` runs the alarm for 10 s; `stop`
/// silences it immediately. Both publish `alarm-active`.
fn al_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("scooter:alarm start:10 → the alarm runs and publishes alarm-active".into());
    send_command(client, "start:10")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.alarm_active(), "the manual start did not activate the alarm");
    check!(
        bus_field(client, StateKey::Alarm, "alarm-active")?.as_deref() == Some("true"),
        "alarm-active not published true"
    );
    let blink = drain_queue(client, Q_BLINKER)?;
    check!(
        blink.first().map(String::as_str) == Some("both"),
        "the manual alarm did not request the hazard cue: {blink:?}"
    );

    steps.push("the pattern sounds the horn on the cadence".into());
    drive(&mut svc, &mut bus, &clock, 400);
    let horn = drain_queue(client, Q_HORN)?;
    check!(horn.iter().any(|v| v == "on"), "no horn pulse: {horn:?}");
    trace.push(TraceEvent::QueuePush {
        queue: Q_HORN.to_string(),
        payload: "on".to_string(),
    });

    steps.push("the 10 s run ends and the alarm silences itself".into());
    drive(&mut svc, &mut bus, &clock, 10_000);
    check!(!svc.alarm_active(), "the 10 s manual alarm did not stop");
    check!(
        bus_field(client, StateKey::Alarm, "alarm-active")?.as_deref() == Some("false"),
        "alarm-active not published false"
    );
    check!(
        drain_queue(client, Q_HORN)?.iter().any(|v| v == "off"),
        "the horn was not silenced at the end of the run"
    );

    steps.push("start again, then scooter:alarm stop silences immediately".into());
    send_command(client, "start:10")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.alarm_active(), "the second start did not activate the alarm");
    send_command(client, "stop")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(!svc.alarm_active(), "stop did not silence the alarm immediately");
    check!(
        drain_queue(client, Q_BLINKER)?.iter().any(|v| v == "off"),
        "stop did not turn the hazards off"
    );
    Ok(())
}

// ---------------------------------------------------------------------- AL-11

/// AL-11 — handlebar movement is gated by `alarm.trigger.handlebar` and only
/// fires after the dwell window; the setting is a live kill switch.
fn al_11(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    push_vehicle(client, "handlebar:position", "on-place")?;
    push_vehicle(client, "handlebar:lock-sensor", "locked")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");

    steps.push("alarm.trigger.handlebar is off: an off-place excursion is inert".into());
    push_vehicle(client, "handlebar:position", "off-place")?;
    drive(&mut svc, &mut bus, &clock, 5_000);
    check!(
        svc.state() == State::Armed,
        "a disabled handlebar trigger escalated: {:?}",
        svc.state()
    );

    steps.push("enable the trigger and let the post-arm settle window elapse".into());
    push_settings(client, "alarm.trigger.handlebar", "true")?;
    drive(&mut svc, &mut bus, &clock, 90_000);
    check!(
        svc.flags().handlebar_settled,
        "the handlebar settle window did not elapse"
    );

    steps.push("on-place → off-place held past the dwell window fires the trigger".into());
    push_vehicle(client, "handlebar:position", "on-place")?;
    drive(&mut svc, &mut bus, &clock, 0);
    push_vehicle(client, "handlebar:position", "off-place")?;
    drive(&mut svc, &mut bus, &clock, 1_000);
    check!(
        svc.state() == State::TriggerLevel1Wait,
        "state={:?}, want trigger_level_1_wait",
        svc.state()
    );
    let source = bus_field(client, StateKey::Alarm, "trigger:source")?;
    check!(
        source.as_deref() == Some("handlebar_position"),
        "trigger:source={source:?}, want handlebar_position"
    );
    note_status(trace, svc.status());
    Ok(())
}

// ---------------------------------------------------------------------- AL-12

/// AL-12 — with `alarm.seatbox-trigger=true`, an unauthorized seatbox opening
/// triggers the alarm.
fn al_12(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, steps, trace, .. } = ctx;

    push_vehicle(client, "state", "stand-by")?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 0).map_err(Fail::new)?;
    svc.subscribe(&mut bus).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(svc.state() == State::Armed, "precondition: not armed");
    check!(
        bus_field(client, StateKey::Settings, "alarm.seatbox-trigger")?.as_deref() == Some("true"),
        "precondition: alarm.seatbox-trigger is not true"
    );

    steps.push("an unauthorized seatbox open while armed triggers level 2".into());
    push_vehicle(client, "seatbox:lock", "open")?;
    drive(&mut svc, &mut bus, &clock, 0);
    check!(
        svc.state() == State::TriggerLevel2,
        "state={:?}, want trigger_level_2",
        svc.state()
    );
    check!(svc.status() == "level-2-triggered", "status={}", svc.status());
    check!(
        drain_queue(client, Q_BLINKER)?.iter().any(|v| v == "both"),
        "the seatbox trigger did not request the hazard cue"
    );
    check!(
        bus_field(client, StateKey::Alarm, "trigger:source")?.as_deref() == Some("seatbox"),
        "trigger:source={:?}, want seatbox",
        bus_field(client, StateKey::Alarm, "trigger:source")?
    );
    note_status(trace, svc.status());
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "AL-01",
        title: "alarm enabled, vehicle → stand-by: delay-armed (5 s) → armed, status published",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_01,
    },
    Scenario {
        id: "AL-02",
        title: "alarm enabled, already in stand-by at startup: delay skipped, straight to armed",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_02,
    },
    Scenario {
        id: "AL-03",
        title: "armed + motion edge: L1 wait, hazards, cooldown → L1, motion → L2 (horn + hazards)",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || "[alarm]\nhonk = true\n".to_string(),
        run: al_03,
    },
    Scenario {
        id: "AL-04",
        title: "hair trigger on: first motion edge gives a short horn pulse; skipped on a wake edge",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || "[alarm]\nhairtrigger = true\nhonk = true\n".to_string(),
        run: al_04,
    },
    Scenario {
        id: "AL-05",
        title: "armed → unlock disarms; scooter:alarm disarm re-arms on next stand-by; disable persists",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_05,
    },
    Scenario {
        id: "AL-06",
        title: "authorized seatbox opening while armed: seatbox-access transient state, alarm inhibited",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_06,
    },
    Scenario {
        id: "AL-07",
        title: "hibernating-imminent: sync motion.prepare-hibernation; failure holds power until verified retry",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: al_07,
    },
    Scenario {
        id: "AL-08",
        title: "fresh wake-cause at startup: consumed (HGET+HDEL), straight to L1 wait, hair trigger skipped",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_08,
    },
    Scenario {
        id: "AL-09",
        title: "suspend inhibitor held in delay_armed/L1*/waiting_movement/seatbox_access, not in armed",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_09,
    },
    Scenario {
        id: "AL-10",
        title: "scooter:alarm start:10 runs the alarm for 10 s; stop silences immediately",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || "[alarm]\nhonk = true\n".to_string(),
        run: al_10,
    },
    Scenario {
        id: "AL-11",
        title: "handlebar movement gated by alarm.trigger.handlebar; dwell window before firing",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_11,
    },
    Scenario {
        id: "AL-12",
        title: "alarm.seatbox-trigger=true: an unauthorized seatbox open triggers the alarm",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: al_12,
    },
];

