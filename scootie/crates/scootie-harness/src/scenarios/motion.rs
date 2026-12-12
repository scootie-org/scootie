//! MOT-01…MOT-06 — the motion service.
//!
//! The unit under test is `scootie_motion::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client) and the harness
//! `Devices` facade standing in for the
//! BMX055 over i²c-3 and the harness virtual clock standing in for time — so the
//! 100 ms apply settle, the 100 ms watchdog poll and the 5 Hz/10 Hz telemetry
//! are exercised without a single wall-clock sleep. Nothing about the system
//! under test is mocked: the motion service is its own code, the bus is a real
//! process, and every hardware action it claims is read back out of the device
//! record.
//!
//! The physical half — the BMX055 i²c-3 framing, the gpio-keys evdev INT line,
//! the real chip — is the H3 row set in `HARDWARE-CHECKLIST.md`, deferred.

use std::thread;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_motion::config::ServiceConfig;
use scootie_motion::consts::{T_HEADING, T_INTERRUPT, T_SENSORS};
use scootie_motion::device::{Imu, ImuError};
use scootie_motion::profile::InterruptPin;
use scootie_motion::Service;

use crate::check;
use crate::devices::{DeviceAction, Devices};
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};


// ------------------------------------------------------------------ scripted imu

/// The scripted BMX055: reads the values the scenario injected through the
/// `Devices` facade and records every register operation (bandwidth, engine
/// config, latch clear, pin map, reset) so a scenario can assert on them and on
/// their virtual timestamps.
struct ScriptedImu<'a> {
    dev: &'a Devices,
}

impl<'a> ScriptedImu<'a> {
    fn new(dev: &'a Devices) -> ScriptedImu<'a> {
        ScriptedImu { dev }
    }

    fn rec(&self, line: &str, value: &str) {
        self.dev.record(line, value);
    }

    fn triple(line: &str) -> [i16; 3] {
        let parts: Vec<i16> = line
            .split(',')
            .filter_map(|s| s.trim().parse::<i16>().ok())
            .collect();
        if parts.len() == 3 {
            [parts[0], parts[1], parts[2]]
        } else {
            [0, 0, 0]
        }
    }
}

impl Imu for ScriptedImu<'_> {
    fn unbind_kernel_driver(&mut self) -> Result<(), ImuError> {
        self.rec("imu:unbind", "");
        Ok(())
    }
    fn init(&mut self) -> Result<(), ImuError> {
        self.rec("imu:init", "");
        if self.dev.input("imu:init-error").as_deref() == Some("1") {
            return Err(ImuError::Transient);
        }
        Ok(())
    }
    fn soft_reset(&mut self) -> Result<(), ImuError> {
        self.rec("imu:soft-reset", "");
        Ok(())
    }
    fn configure_gyro(&mut self) -> Result<(), ImuError> {
        self.rec("imu:configure-gyro", "");
        Ok(())
    }
    fn calibrate_gyro(&mut self, samples: u32) -> Result<(), ImuError> {
        self.rec("imu:calibrate-gyro", &samples.to_string());
        Ok(())
    }
    fn suspend_aux_sensors(&mut self) -> Result<(), ImuError> {
        self.rec("imu:suspend-aux", "");
        Ok(())
    }
    fn resume_aux_sensors(&mut self) -> Result<(), ImuError> {
        self.rec("imu:resume-aux", "");
        Ok(())
    }
    fn set_bandwidth(&mut self, bw: u8) -> Result<(), ImuError> {
        self.rec("imu:bw", &format!("{bw:02x}"));
        Ok(())
    }
    fn disable_any_motion(&mut self) -> Result<(), ImuError> {
        self.rec("imu:disable-any-motion", "");
        Ok(())
    }
    fn enable_any_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError> {
        self.rec("imu:enable-any-motion", &format!("{threshold:02x},{duration:02x}"));
        Ok(())
    }
    fn disable_slow_no_motion(&mut self) -> Result<(), ImuError> {
        self.rec("imu:disable-slow-motion", "");
        Ok(())
    }
    fn configure_slow_no_motion(&mut self, threshold: u8, duration: u8) -> Result<(), ImuError> {
        self.rec("imu:configure-slow-motion", &format!("{threshold:02x},{duration:02x}"));
        Ok(())
    }
    fn enable_slow_no_motion(&mut self, on: bool) -> Result<(), ImuError> {
        self.rec("imu:enable-slow-motion", if on { "true" } else { "false" });
        Ok(())
    }
    fn configure_interrupt_pins(&mut self, pin: InterruptPin, latched: bool) -> Result<(), ImuError> {
        self.rec("imu:pins", &format!("{},{}", pin.as_str(), latched));
        Ok(())
    }
    fn disable_interrupt_mapping(&mut self) -> Result<(), ImuError> {
        self.rec("imu:disable-map", "");
        Ok(())
    }
    fn map_any_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError> {
        self.rec("imu:map-any-motion", pin.as_str());
        Ok(())
    }
    fn map_slow_motion_to_pins(&mut self, pin: InterruptPin) -> Result<(), ImuError> {
        self.rec("imu:map-slow-motion", pin.as_str());
        Ok(())
    }
    fn clear_latched_interrupt(&mut self) -> Result<(), ImuError> {
        self.rec("imu:clear-latch", "");
        // The clear takes effect: the latch reads back clear until a new edge.
        self.dev.inject("imu:int-status-0", "00");
        Ok(())
    }
    fn read_int_status_0(&mut self) -> Result<u8, ImuError> {
        let v = self.dev.input("imu:int-status-0").unwrap_or_else(|| "00".to_string());
        let b = u8::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0);
        self.rec("imu:rd-int-status-0", &format!("{b:02x}"));
        Ok(b)
    }
    fn int_edge_pending(&mut self) -> bool {
        if self.dev.input("imu:int-edge").as_deref() == Some("1") {
            self.dev.inject("imu:int-edge", "0");
            self.rec("imu:edge", "");
            true
        } else {
            false
        }
    }
    fn read_accel(&mut self) -> Result<[i16; 3], ImuError> {
        self.dev
            .input("imu:accel")
            .map(|v| ScriptedImu::triple(&v))
            .ok_or(ImuError::Transient)
    }
    fn read_gyro(&mut self) -> Result<[i16; 3], ImuError> {
        self.dev
            .input("imu:gyro")
            .map(|v| ScriptedImu::triple(&v))
            .ok_or(ImuError::Transient)
    }
    fn read_mag(&mut self) -> Result<[i16; 3], ImuError> {
        self.dev
            .input("imu:mag")
            .map(|v| ScriptedImu::triple(&v))
            .ok_or(ImuError::Transient)
    }
}

// ------------------------------------------------------------------ scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

/// A level accel (1 g down) and a magnetometer vector that yields a 17° heading
/// after the axis remap + yaw offset — the firmware-free fixture MOT-05 asserts.
fn inject_level_imu(dev: &Devices) {
    dev.inject("imu:accel", "0,0,-1024");
    dev.inject("imu:gyro", "0,0,0");
    dev.inject("imu:mag", "173,339,989");
}

fn push_alarm(client: &mut Client, status: &str) -> Result<(), Fail> {
    client
        .state_push(StateKey::Alarm, &[("status".to_string(), Val::Text(status.to_string()))])
        .map_err(|e| Fail::new(format!("push alarm.status={status}: {e}")))?;
    Ok(())
}

fn push_pm(client: &mut Client, state: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text(state.to_string()))],
        )
        .map_err(|e| Fail::new(format!("push power-manager.state={state}: {e}")))?;
    Ok(())
}

/// Pump the bus subscription diff (the change the scenario just wrote), then
/// advance the virtual clock and run the service's clocked steps — so the
/// profile derived from a write is applied within the same step (battery's
/// `drive` + `pump`, ordered so the settle lands in-window).
fn drive(
    svc: &mut Service,
    bus: &mut Client,
    imu: &mut ScriptedImu<'_>,
    clock: &crate::Clock,
    ms: u64,
) {
    svc.pump(bus, imu);
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, imu);
}

fn bus_field(client: &mut Client, key: StateKey, field: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(field).map(|v| v.to_string()))
}

fn actions(dev: &Devices, line: &str) -> Vec<DeviceAction> {
    dev.recorded().into_iter().filter(|a| a.line == line).collect()
}

/// Read the next entry on `topic`, skipping other notifications.
fn read_topic(client: &mut Client, topic: &str) -> Result<String, Fail> {
    for _ in 0..64 {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic: t, payload, .. } if t == topic => {
                return Ok(String::from_utf8_lossy(&payload).into_owned());
            }
            _ => continue,
        }
    }
    Err(Fail::new(format!("no {topic} entry arrived")))
}

fn drain_topics(client: &mut Client, n: usize) -> Result<Vec<(String, String)>, Fail> {
    let mut out = Vec::new();
    for _ in 0..n {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic, payload, .. } => {
                out.push((topic, String::from_utf8_lossy(&payload).into_owned()));
            }
            other => return Err(Fail::new(format!("unexpected notification {other:?}"))),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------- MOT-01

/// MOT-01 — `alarm.status` / `power-manager.state` change re-derives the chip
/// profile per the mapping table; `motion.current-profile` is published.
fn mot_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    steps.push("startup applies idle (the defence against a previous owner's half-state)".into());
    svc.start(&mut bus, &mut imu);
    // Streaming runs unconditionally but the reads keep the error path quiet.
    let _ = client.topic_subscribe(T_SENSORS, 0);
    let _ = client.topic_subscribe(T_HEADING, 0);
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);
    let got = bus_field(client, StateKey::Motion, "current-profile")?;
    check!(got.as_deref() == Some("idle"), "startup profile={got:?}, want idle");

    // The mapping table from motion.md "Chip Profile Derivation".
    let table = [
        ("disabled", "running", "idle"),
        ("armed", "running", "armed-awake"),
        ("armed", "hibernating-imminent", "armed-hibernation"),
        ("level-1-triggered", "running", "level1"),
        ("level-2-triggered", "running", "waiting"),
    ];
    for (alarm, pm, want) in table {
        steps.push(format!("alarm.status={alarm}, power-manager.state={pm} → {want}"));
        push_alarm(client, alarm)?;
        push_pm(client, pm)?;
        drive(&mut svc, &mut bus, &mut imu, &clock, 200);
        let got = bus_field(client, StateKey::Motion, "current-profile")?;
        check!(
            got.as_deref() == Some(want),
            "current-profile={got:?}, want {want} (alarm={alarm}, pm={pm})"
        );
        trace.push(crate::trace::TraceEvent::StateSet {
            key: "motion".to_string(),
            field: "current-profile".to_string(),
            value: want.to_string(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------- MOT-02

/// MOT-02 — a profile that enables interrupts, then a motion edge: the
/// `motion:interrupt` envelope `{type:"edge",engine:"any-motion"|"slow-motion"}`
/// is published and the latch is cleared.
fn mot_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    svc.start(&mut bus, &mut imu);
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);

    steps.push("arm: the any-motion profile is applied and the interrupt sources re-armed".into());
    push_alarm(client, "armed")?;
    push_pm(client, "running")?;
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);
    let got = bus_field(client, StateKey::Motion, "current-profile")?;
    check!(got.as_deref() == Some("armed-awake"), "profile={got:?}, want armed-awake");
    check!(svc.interrupt_enabled(), "interrupt sources not armed after armed-awake");

    client
        .topic_subscribe(T_INTERRUPT, 0)
        .map_err(|e| Fail::new(format!("subscribe {T_INTERRUPT}: {e}")))?;

    steps.push("a slope edge latches INT_STATUS_0; the watchdog polls and clears it".into());
    dev.inject("imu:int-status-0", "04");
    let clears_before = actions(dev, "imu:clear-latch").len();
    drive(&mut svc, &mut bus, &mut imu, &clock, 100);
    let payload = read_topic(client, T_INTERRUPT)?;
    check!(
        payload.contains("\"type\":\"edge\""),
        "envelope is not an edge: {payload}"
    );
    check!(
        payload.contains("\"engine\":\"any-motion\""),
        "engine not read from the latched slope bit: {payload}"
    );
    let clears = actions(dev, "imu:clear-latch");
    check!(
        clears.len() > clears_before,
        "the latch was not cleared after the edge"
    );
    // The read precedes the clear: the engine is decided from the latch itself.
    let rec = dev.recorded();
    let reads = rec.iter().rposition(|a| a.line == "imu:rd-int-status-0");
    let last_clear = rec.iter().rposition(|a| a.line == "imu:clear-latch");
    check!(
        matches!((reads, last_clear), (Some(r), Some(c)) if r < c),
        "INT_STATUS_0 was not read before the latch was cleared"
    );
    let ts = bus_field(client, StateKey::Motion, "last-interrupt-timestamp")?;
    check!(
        ts.as_deref() == Some("500"),
        "last-interrupt-timestamp={ts:?}, want 500 (the edge clock reading)"
    );

    steps.push("a slow/no-motion edge publishes the other engine name".into());
    dev.inject("imu:int-status-0", "08");
    drive(&mut svc, &mut bus, &mut imu, &clock, 100);
    let payload = read_topic(client, T_INTERRUPT)?;
    check!(
        payload.contains("\"engine\":\"slow-motion\""),
        "engine not read from the latched slow/no-motion bit: {payload}"
    );

    steps.push(
        "fast path: a gpio-keys evdev edge is serviced without the 100 ms poller tick".into(),
    );
    // With `--evdev-device` set, the watcher publishes an edge the moment the INT
    // line fires; the watchdog poll is not due, so only the fast path can answer.
    svc.cfg.evdev_device = Some("/dev/input/by-path/platform-gpio-keys-event".into());
    dev.inject("imu:int-status-0", "04");
    dev.inject("imu:int-edge", "1");
    let edges_before = actions(dev, "imu:edge").len();
    let t = clock.now_ms();
    svc.advance_to(t, &mut bus, &mut imu); // no clock advance: poller not due
    let payload = read_topic(client, T_INTERRUPT)?;
    check!(
        payload.contains("\"type\":\"edge\"") && payload.contains("\"engine\":\"any-motion\""),
        "the evdev edge did not publish the any-motion envelope: {payload}"
    );
    check!(
        actions(dev, "imu:edge").len() > edges_before,
        "the gpio-keys INT line was never consulted (int_edge_pending)"
    );
    Ok(())
}

// ---------------------------------------------------------------------- MOT-03

/// MOT-03 — `INT_STATUS_0` latched at boot is a wake-from-hibernation: one
/// `motion:interrupt {type:"wake-hibernation"}` plus the durable `wake-cause`.
fn mot_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    steps.push("the chip is already asserting INT at boot (latched slope bit)".into());
    dev.inject("imu:int-status-0", "04");
    client
        .topic_subscribe(T_INTERRUPT, 0)
        .map_err(|e| Fail::new(format!("subscribe {T_INTERRUPT}: {e}")))?;

    svc.start(&mut bus, &mut imu);
    let got = bus_field(client, StateKey::Motion, "wake-cause")?;
    check!(got.is_none(), "wake-cause written before the chip was put into idle: {got:?}");

    drive(&mut svc, &mut bus, &mut imu, &clock, 200);
    let payload = read_topic(client, T_INTERRUPT)?;
    check!(
        payload.contains("\"type\":\"wake-hibernation\""),
        "not the wake sentinel: {payload}"
    );
    let cause = bus_field(client, StateKey::Motion, "wake-cause")?;
    check!(
        cause.as_deref() == Some("200"),
        "wake-cause={cause:?}, want 200 (written once, after idle)"
    );

    steps.push("further clock advance must not re-write the sentinel".into());
    drive(&mut svc, &mut bus, &mut imu, &clock, 1_000);
    let cause2 = bus_field(client, StateKey::Motion, "wake-cause")?;
    check!(
        cause2 == cause,
        "wake-cause changed on a later drive: {cause:?} → {cause2:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------- MOT-04

/// MOT-04 — hibernation imminent with the alarm armed: the `prepare-hibernation`
/// RPC answers `{programmed:true,profile:"armed-hibernation"}` within the call
/// timeout (broker-enforced) after the chip is programmed, honouring the same
/// 100 ms settle as the reactive path; and a handler that never completes is
/// failed by the broker with `rpc deadline exceeded`.
fn mot_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    svc.start(&mut bus, &mut imu);
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);

    steps.push("precondition: alarm armed, power-manager hibernating-imminent".into());
    push_alarm(client, "armed")?;
    push_pm(client, "hibernating-imminent")?;

    let maps_before = actions(dev, "imu:map-any-motion").len();

    // The caller is a real bus client on its own connection; the SUT serves the
    // routed invoke from its own connection. Both go through the broker.
    let caller_sock = socket.clone();
    let caller = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut c = Client::connect(&caller_sock).map_err(|e| e.to_string())?;
        c.rpc_call(
            "motion.prepare-hibernation",
            br#"{"profile":"armed-hibernation"}"#,
            1_500,
        )
    });

    steps.push("the handler parks the apply at the settle and answers nothing yet".into());
    let handled = svc
        .serve_rpc_once(&mut bus, &mut imu)
        .map_err(|e| Fail::new(format!("serve_rpc_once: {e}")))?;
    check!(
        handled.method == "motion.prepare-hibernation",
        "served {handled:?}"
    );
    check!(
        !handled.replied,
        "the handler answered before the 100 ms settle elapsed"
    );
    let first_clear = actions(dev, "imu:clear-latch")
        .last()
        .expect("a latch clear on entry")
        .at_ms;

    steps.push("the settle elapses on the virtual clock; the reply is sent then".into());
    clock.advance(100);
    svc.advance_to(clock.now_ms(), &mut bus, &mut imu);
    let reply = caller
        .join()
        .map_err(|_| Fail::new("rpc caller panicked"))?
        .map_err(|e| Fail::new(format!("rpc_call failed within the deadline: {e}")))?;

    // The load-bearing settle is honoured on the RPC path, not collapsed to 0.
    let second_clear = actions(dev, "imu:clear-latch")
        .last()
        .expect("a second latch clear")
        .at_ms;
    check!(
        second_clear == first_clear + 100,
        "the RPC path cleared the latch at {first_clear} ms and {second_clear} ms, want 100 ms apart"
    );

    let reply = String::from_utf8_lossy(&reply).into_owned();
    check!(
        reply.contains("\"programmed\":true") && reply.contains("\"profile\":\"armed-hibernation\""),
        "reply={reply}"
    );

    let maps = actions(dev, "imu:map-any-motion");
    check!(
        maps.len() > maps_before,
        "the hibernation profile was not programmed into the chip registers"
    );
    check!(
        maps.last().expect("a map").at_ms == second_clear,
        "the pin map landed before the settle closed"
    );
    let got = bus_field(client, StateKey::Motion, "current-profile")?;
    check!(
        got.as_deref() == Some("armed-hibernation"),
        "current-profile={got:?}, want armed-hibernation"
    );

    // The other half of the deadline contract: a handler whose settle is never
    // driven must be failed by the broker, not hang the caller. The profile is
    // moved back to idle first so the retry is a real change, not a no-op.
    steps.push("a handler that exceeds the call timeout is a broker error".into());
    // A confirmed wake profile remains pinned while PM is preparing sleep.
    // Return to running before asking the reactive path to restore idle.
    push_pm(client, "running")?;
    push_alarm(client, "disabled")?;
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);
    let late_sock = socket.clone();
    let late = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut c = Client::connect(&late_sock).map_err(|e| e.to_string())?;
        c.rpc_call(
            "motion.prepare-hibernation",
            br#"{"profile":"armed-hibernation"}"#,
            1_500,
        )
    });
    let parked = svc
        .serve_rpc_once(&mut bus, &mut imu)
        .map_err(|e| Fail::new(format!("serve_rpc_once (late): {e}")))?;
    check!(!parked.replied, "the late handler answered inline");
    let err = late
        .join()
        .map_err(|_| Fail::new("late rpc caller panicked"))?
        .expect_err("a handler that never answers must time out");
    check!(
        err.contains("rpc deadline exceeded"),
        "the broker did not enforce the deadline: {err}"
    );
    Ok(())
}

// ---------------------------------------------------------------------- MOT-07

/// MOT-07 — no BMX055: the target backend's `init` is a HAL stub. `start` still
/// registers the method and the fault is recorded for `motion.last-error`; the
/// handler answers a well-formed `programmed:false` immediately instead of
/// leaving the caller (the alarm's handshake) to its deadline.
fn mot_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    dev.inject("imu:init-error", "1");
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    steps.push("start with a failing IMU: recorded as a fault, not fatal".into());
    svc.start(&mut bus, &mut imu);
    let last = bus_field(client, StateKey::Motion, "last-error")?;
    check!(
        last.as_deref().is_some_and(|e| e.contains("sensor init")),
        "motion.last-error={last:?}, want the sensor init fault"
    );

    steps.push("the registered handler answers programmed:false without touching the chip".into());
    let caller_sock = socket.clone();
    let caller = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut c = Client::connect(&caller_sock).map_err(|e| e.to_string())?;
        c.rpc_call(
            "motion.prepare-hibernation",
            br#"{"profile":"armed-hibernation"}"#,
            1_500,
        )
    });
    let handled = svc
        .serve_rpc_once(&mut bus, &mut imu)
        .map_err(|e| Fail::new(format!("serve_rpc_once: {e}")))?;
    check!(
        handled.method == "motion.prepare-hibernation",
        "served {handled:?}"
    );
    check!(handled.replied, "the uninitialised chip parked the call");
    let reply = caller
        .join()
        .map_err(|_| Fail::new("rpc caller panicked"))?
        .map_err(|e| Fail::new(format!("the reply should not wait out the deadline: {e}")))?;
    let reply = String::from_utf8_lossy(&reply).into_owned();
    check!(
        reply.contains("\"programmed\":false") && reply.contains("\"profile\":\"armed-hibernation\""),
        "reply={reply}"
    );
    check!(
        actions(dev, "imu:reset").is_empty(),
        "the handler wrote the chip after a failed init"
    );
    Ok(())
}

// ---------------------------------------------------------------------- MOT-05

/// MOT-05 — streaming: `motion:sensors` at 10 Hz and `motion:heading` at 5 Hz
/// with a tilt-compensated heading.
fn mot_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    client
        .topic_subscribe(T_SENSORS, 0)
        .map_err(|e| Fail::new(format!("subscribe {T_SENSORS}: {e}")))?;
    client
        .topic_subscribe(T_HEADING, 0)
        .map_err(|e| Fail::new(format!("subscribe {T_HEADING}: {e}")))?;

    svc.start(&mut bus, &mut imu);
    steps.push("one second of streaming: 10 sensors samples, 5 heading samples".into());
    clock.advance(1_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut imu);

    let entries = drain_topics(client, 15)?;
    let sensors: Vec<&String> = entries
        .iter()
        .filter(|(t, _)| t == T_SENSORS)
        .map(|(_, p)| p)
        .collect();
    let headings: Vec<&String> = entries
        .iter()
        .filter(|(t, _)| t == T_HEADING)
        .map(|(_, p)| p)
        .collect();
    check!(
        sensors.len() == 10,
        "motion:sensors published {}×, want 10 (10 Hz over 1 s)",
        sensors.len()
    );
    check!(
        headings.len() == 5,
        "motion:heading published {}×, want 5 (5 Hz over 1 s)",
        headings.len()
    );

    check!(
        sensors[0].contains("\"unit\":\"g\"") && sensors[0].contains("\"mag\""),
        "sensor reading is not the accel/gyro/mag envelope: {}",
        sensors[0]
    );
    check!(
        sensors[0].contains("\"unit\":\"uT\""),
        "the magnetometer axis unit is not uT: {}",
        sensors[0]
    );

    let h = headings[4];
    check!(
        h.contains("\"tilt_compensated\":true"),
        "heading is not tilt-compensated on a 1 g fixture: {h}"
    );
    check!(
        h.contains("\"heading_deg\":17.000"),
        "tilt-compensated heading is not 17°: {h}"
    );
    check!(
        h.contains("\"heading_raw_deg\":17.000") && h.contains("\"heading_fast_deg\":17.000"),
        "the heading channels disagree on a steady sample: {h}"
    );
    Ok(())
}

// ---------------------------------------------------------------------- MOT-06

/// MOT-06 — a profile change double-clears the latch with a 100 ms settle
/// between the clears, and only then maps the engine to the pin (the
/// transient-slope guard).
fn mot_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let dev: &Devices = devices;
    inject_level_imu(dev);
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = ScriptedImu::new(dev);

    svc.start(&mut bus, &mut imu);
    drive(&mut svc, &mut bus, &mut imu, &clock, 200);

    steps.push("a profile change starts the apply sequence: reset, bandwidth, engine, pins".into());
    push_alarm(client, "armed")?;
    push_pm(client, "running")?;
    svc.pump(&mut bus, &mut imu);
    let clears = actions(dev, "imu:clear-latch");
    check!(
        clears.len() >= 3,
        "the apply sequence did not clear the latch on entry: {} clears",
        clears.len()
    );
    let first_clear = clears.last().expect("a clear").at_ms;
    check!(first_clear == 200, "first clear at {first_clear} ms, want 200");

    steps.push("within the settle window there is no second clear".into());
    drive(&mut svc, &mut bus, &mut imu, &clock, 50); // t = 250
    check!(
        !actions(dev, "imu:clear-latch").iter().any(|c| c.at_ms == 250),
        "the latch was cleared inside the settle window"
    );
    check!(
        actions(dev, "imu:map-any-motion").is_empty(),
        "the engine was mapped to the pin before the settle elapsed"
    );

    steps.push("the settle elapses: clear again, then map the engine to the pin".into());
    drive(&mut svc, &mut bus, &mut imu, &clock, 50); // t = 300
    let clears = actions(dev, "imu:clear-latch");
    let second = clears.last().expect("a second clear").at_ms;
    check!(
        second == first_clear + 100,
        "the two clears are {first_clear} ms and {second} ms apart, want 100 ms"
    );

    let maps = actions(dev, "imu:map-any-motion");
    check!(
        maps.len() == 1 && maps[0].value == "both",
        "the any-motion engine was not mapped to both INT pins: {maps:?}"
    );
    check!(
        maps[0].at_ms == second,
        "the pin map lands at {} ms, want after the second clear ({second} ms)",
        maps[0].at_ms
    );

    let rec = dev.recorded();
    let clear_idx = rec.iter().rposition(|a| a.line == "imu:clear-latch");
    let map_idx = rec.iter().rposition(|a| a.line == "imu:map-any-motion");
    check!(
        matches!((clear_idx, map_idx), (Some(c), Some(m)) if m > c),
        "the engine→pin map did not follow the second latch clear"
    );

    let got = bus_field(client, StateKey::Motion, "current-profile")?;
    check!(
        got.as_deref() == Some("armed-awake"),
        "current-profile={got:?}, want armed-awake"
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "MOT-01",
        title: "alarm/power state change re-derives the chip profile; current-profile published",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_01,
    },
    Scenario {
        id: "MOT-02",
        title: "profile applied → motion edge: motion:interrupt envelope, latch cleared",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_02,
    },
    Scenario {
        id: "MOT-03",
        title: "INT latched at boot → wake-hibernation sentinel + durable wake-cause, once",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_03,
    },
    Scenario {
        id: "MOT-04",
        title: "prepare-hibernation RPC → {programmed:true,profile:armed-hibernation} under deadline",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_04,
    },
    Scenario {
        id: "MOT-05",
        title: "streaming: motion:heading 5 Hz tilt-compensated + motion:sensors 10 Hz",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_05,
    },
    Scenario {
        id: "MOT-06",
        title: "profile change: double latch clear with 100 ms settle before engine→pin map",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_06,
    },
    Scenario {
        id: "MOT-07",
        title: "uninitialised IMU: RPC still registered, prepare-hibernation answers programmed:false",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: mot_07,
    },
];
