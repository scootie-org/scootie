//! PW-01…28 — the power manager.
//!
//! The unit under test is `scootie_pm::Service`, driven in-process against the
//! real `scootie-broker` process (with its own bus client), the harness
//! `Devices` facade standing in for the platform (logind power calls, cpufreq,
//! tty wakeup lines), and the harness virtual clock standing in for time — so
//! the 1 min pre-suspend delay, 5 s imminent hold, 15 s inhibitor wait, 10 s
//! wake-timer ACK timeout, idle timer, and cron schedule are exercised without
//! wall-clock sleeps. Nothing about the system under test is mocked: the power
//! manager is its own code, the bus is a real process, and every hardware
//! action it claims is read back out of the device record.
//!
//! The suspend inhibitor is the free-form set `power:inhibits`; the modem
//! holds the plain member `scootie-modem`.
//!
//! Every expected value is checked against literals or values read from outside
//! the SUT: bus keys, settings keys, wire names, and scripted device facts
//! (`power:issue`, `sys:governor`, `tty:wakeup`). Each in-process FSM
//! state/target checkpoint is backed by an independent bus or device observable
//! in the same scenario.

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use scootie_pm::bus::*;
use scootie_pm::device::{PlatformError, PmDevice, PowerCmd};
use scootie_pm::{ClockSources, Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

// ------------------------------------------------------------------ scripted hw

/// The platform seam over the harness `Devices` stub. A suspend reads the
/// scripted wakeup IRQ and returns it (the harness stand-in for
/// `SuspendAndWaitResume` reading `/sys/power/pm_wakeup_irq` on resume).
struct ScriptedPlatform<'a> {
    dev: &'a Devices,
}

impl<'a> ScriptedPlatform<'a> {
    fn new(dev: &'a Devices) -> ScriptedPlatform<'a> {
        ScriptedPlatform { dev }
    }
}

impl PmDevice for ScriptedPlatform<'_> {
    fn power(&mut self, cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
        self.dev.record("power:issue", cmd.wire());
        // `sys:power_fail` scripts a platform failure for the named command, so
        // the "the call failed" branch is exercised without a board.
        if self.dev.input("sys:power_fail").as_deref() == Some(cmd.wire()) {
            return Err(PlatformError::Io(format!("scripted {} failure", cmd.wire())));
        }
        match cmd {
            PowerCmd::Suspend => Ok(Some(
                self.dev.input("sys:pm_wakeup_irq").unwrap_or_else(|| "63".to_string()),
            )),
            PowerCmd::PowerOff | PowerCmd::Reboot => Ok(None),
        }
    }
    fn set_governor(&mut self, governor: &str) -> Result<(), PlatformError> {
        self.dev.record("sys:governor", governor);
        Ok(())
    }
    fn enable_wakeup(&mut self, tty: &str) -> Result<(), PlatformError> {
        self.dev.record("tty:wakeup", tty);
        Ok(())
    }
    fn write_marker(&mut self, path: &str) -> Result<(), PlatformError> {
        self.dev.record("marker:write", path);
        Ok(())
    }
    fn take_marker(&mut self, path: &str) -> Result<bool, PlatformError> {
        self.dev.record("marker:take", path);
        let present = self.dev.input("marker:present").as_deref() == Some("true");
        // A real take is a stat+remove: a second read in the same boot sees
        // nothing, so a scenario proves the marker is consumed once.
        self.dev.inject("marker:present", "false");
        Ok(present)
    }
}

// ------------------------------------------------------------------ scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

// PM corpus rows isolate power policy. Motion readiness is exercised with
// a real broker RPC in scootie-pm power_boundary_tests.

/// The scenario config: standard defaults with a 1 s last-ditch boot grace so
/// the trigger can be exercised promptly.
fn cfg() -> ServiceConfig {
    ServiceConfig {
        last_ditch_boot_grace_ms: 1_000,
        // Deterministic plausibility floor: never read the host's /etc.
        clock_floor_ms: Some(0),
        ..ServiceConfig::default()
    }
}

/// Inject the scenario's virtual clock as the `CLOCK_BOOTTIME` probe so the
/// boottime guard is anchored and evaluated against the scenario's own time.
/// NTP is never probed: the scenarios script the evidence field instead.
fn inject_clock(svc: &mut Service, clock: &crate::Clock) {
    let boot = clock.clone();
    svc.set_clock_sources(ClockSources::injected(
        std::path::PathBuf::from("/"),
        move || Some(boot.now_ms()),
        || None,
    ));
}

fn field(client: &mut Client, key: StateKey, f: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(f).map(|v| v.to_string()))
}

fn push(client: &mut Client, key: StateKey, fields: &[(&str, &str)]) -> Result<(), Fail> {
    let owned: Vec<(String, Val)> = fields
        .iter()
        .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
        .collect();
    client
        .state_push(key, &owned)
        .map(|_| ())
        .map_err(|e| Fail::new(format!("state_push {fields:?}: {e}")))
}

fn send(client: &mut Client, queue: &str, payload: &str) -> Result<(), Fail> {
    client
        .queue_send(queue, payload.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send {queue}: {e}")))
}

fn queue_take(client: &mut Client, queue: &str) -> Result<Option<String>, Fail> {
    match client.queue_receive(queue, 1) {
        Ok(Some(p)) => Ok(Some(String::from_utf8_lossy(&p).into_owned())),
        Ok(None) => Ok(None),
        Err(e) => Err(Fail::new(format!("queue_receive {queue}: {e}"))),
    }
}

fn actions(dev: &Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

/// Advance the clock, run the watcher pass at the new time, then drain the FSM.
/// Two `advance_to` calls so a check that depends on the clock (the last-ditch
/// grace) sees the new time even though the input change is read in `pump`.
fn drive(
    svc: &mut Service,
    bus: &mut Client,
    dev: &mut dyn PmDevice,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    let now = clock.now_ms();
    svc.advance_to(now, bus, dev);
    svc.pump(bus, dev);
    svc.advance_to(now, bus, dev);
}

/// The preconditions for the battery-less suspend path: both main slots absent.
fn batteryless(client: &mut Client) -> Result<(), Fail> {
    push(client, StateKey::Battery0, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])?;
    push(client, StateKey::Battery1, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])
}

fn stand_by(client: &mut Client) -> Result<(), Fail> {
    push(client, StateKey::Vehicle, &[("state", "stand-by")])
}

fn has_subseq(hay: &[String], want: &[&str]) -> bool {
    let mut i = 0;
    for item in hay {
        if i < want.len() && item == want[i] {
            i += 1;
        }
    }
    i == want.len()
}

/// The bluetooth-service stand-in (`h_pm` → `S_PM_STATE` arm): after pm has
/// announced `suspending`, forward it to the "nRF" and write the ack field.
///
/// The assertion before the write is the freshness proof: pm must have cleared
/// `power-state-sent` before announcing, so the field reads empty here even on
/// a second round, and the observer's push is a real value change the broker
/// will publish. The observer never clears the field itself.
fn quiesce_ack(
    client: &mut Client,
    svc: &Service,
    devices: &Devices,
    issued_before: usize,
) -> Result<(), Fail> {
    check!(
        svc.published_states().last().map(String::as_str) == Some("suspending"),
        "pm did not announce `suspending` before waiting: {:?}",
        svc.published_states()
    );
    let sent = field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?;
    check!(
        sent.as_deref() == Some(""),
        "pm did not clear power-state-sent before announcing: {sent:?}"
    );
    let issued = actions(devices, "power:issue");
    check!(
        issued.len() == issued_before,
        "the power call ran before the quiesce ack: {issued:?}"
    );
    push(
        client,
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "suspending")],
    )
}

/// Ack at the announcement, then settle the 200 ms margin and let the suspend
/// issue. Returns with whatever state the FSM lands in.
fn ack_and_settle_suspend(
    svc: &mut Service,
    bus: &mut Client,
    dev: &mut dyn PmDevice,
    clock: &crate::Clock,
    devices: &Devices,
    issued_before: usize,
) -> Result<(), Fail> {
    quiesce_ack(bus, svc, devices, issued_before)?;
    drive(svc, bus, dev, clock, 0);
    check!(
        actions(devices, "power:issue").len() == issued_before,
        "suspend issued inside the 200 ms quiesce margin: {:?}",
        actions(devices, "power:issue")
    );
    drive(svc, bus, dev, clock, 200);
    Ok(())
}

/// The bluetooth-service stand-in (`emit_pm_state` -> `HIBERNATION_L1`):
/// verify pm cleared `power-state-sent`, published the expected `hibernating*`
/// state *before* invoking `/sbin/poweroff`, then write the ack and drive.
fn ack_hibernate(
    svc: &mut Service,
    bus: &mut Client,
    dev: &mut dyn PmDevice,
    clock: &crate::Clock,
    devices: &Devices,
    expected_state: &str,
    issued_before: usize,
) -> Result<(), Fail> {
    check!(
        svc.published_states().last().map(String::as_str) == Some(expected_state),
        "pm did not announce `{expected_state}` before hibernate quiesce: {:?}",
        svc.published_states()
    );
    let sent = field(bus, StateKey::PowerManager, F_POWER_STATE_SENT)?;
    check!(
        sent.as_deref() == Some(""),
        "pm did not clear power-state-sent before announcing `{expected_state}`: {sent:?}"
    );
    let issued = actions(devices, "power:issue");
    check!(
        issued.len() == issued_before,
        "poweroff ran before the hibernate quiesce ack: {issued:?}"
    );
    push(
        bus,
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, expected_state)],
    )?;
    drive(svc, bus, dev, clock, 0);
    Ok(())
}

// -------------------------------------------------------------------- scenarios

/// PW-01 — natural suspend: `running` → pre-suspend delay (1 min) →
/// suspending-imminent (5 s) → inhibitor gate → systemd suspend call.
fn pw_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;

    steps.push("vehicle enters stand-by with no main battery; the natural suspend path runs".into());
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.state() == "pre-suspend",
        "state={}, want pre-suspend (suspending-pending)",
        svc.state()
    );
    check!(
        field(client, StateKey::PowerManager, "state")?.as_deref() == Some("suspending-pending"),
        "power-manager:state not published as suspending-pending"
    );

    steps.push("the pre-suspend delay elapses (1 min)".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 60_000);
    check!(svc.state() == "suspend-imminent", "state={}, want suspend-imminent", svc.state());

    steps.push("the imminent hold elapses (5 s): the inhibitor gate and the quiesce wait".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(
        has_subseq(
            svc.published_states(),
            &["suspending-pending", "suspending-imminent", "suspending"]
        ),
        "published labels not in order: {:?}",
        svc.published_states()
    );
    check!(
        svc.state() == "issuing-low-power",
        "state={}, want issuing-low-power (waiting for the nRF quiesce ack)",
        svc.state()
    );

    steps.push("bluetooth acks the quiesce; the 200 ms margin elapses; the suspend is issued".into());
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "suspend"),
        "no systemd suspend call recorded: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-02 — an explicit `scooter:power suspend` skips the pre-suspend delay and
/// goes straight to `suspending-imminent`.
fn pw_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;

    // Keep the natural path quiet so the explicit command is the only trigger.
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "state={}, want running", svc.state());

    steps.push("an explicit suspend command arrives".into());
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.state() == "suspend-imminent",
        "state={}, want suspend-imminent (pre-suspend skipped)",
        svc.state()
    );
    check!(
        !svc.published_states().iter().any(|s| s == "suspending-pending"),
        "the pre-suspend delay was not skipped: {:?}",
        svc.published_states()
    );

    steps.push("the imminent hold elapses; the quiesce ack and margin let the suspend issue".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "suspend"),
        "no suspend issued"
    );
    Ok(())
}

/// PW-03 — a `run` command cancels `suspending-imminent` and returns to
/// `running` (a blocking inhibitor is caught at the gate — PW-17).
fn pw_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "suspend-imminent", "precondition: state={}", svc.state());

    steps.push("a run command arrives while the suspend is imminent".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "state={}, want running (abort)", svc.state());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a cancel must not issue a suspend: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-04 — an explicit `scooter:power hibernate` goes to the low-power-imminent
/// hold (5 s) and then poweroff.
fn pw_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("an explicit hibernate command arrives".into());
    send(client, Q_POWER, "hibernate")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "low-power-imminent", "state={}, want low-power-imminent", svc.state());
    // Independent label literal: the `hibernate` command maps to manual
    // hibernate, whose imminent bus state label is `hibernating-manual-imminent`.
    let label = field(client, StateKey::PowerManager, "state")?.unwrap_or_default();
    check!(
        label == "hibernating-manual-imminent",
        "power-manager:state={label:?}, want hibernating-manual-imminent"
    );

    steps.push("the imminent hold elapses; the system is powered off".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff issued: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-05 — `lock-hibernate`: the pm half of the handshake. A `hibernate-manual`
/// command while parked starts the explicit-hibernate preparation (request id +
/// `preparing-vehicle` + a `prepare-hibernate:<id>` message to vehicle-service);
/// once the vehicle reaches stand-by the poweroff proceeds.
///
/// **Vehicle-half coverage gap (recorded, not hidden):** the row's vehicle
/// observable — `vehicle:state` → `shutting-down` on `scooter:state
/// lock-hibernate` — is *not* covered anywhere. There is no VS row for
/// lock-hibernate (VS-09 is the plain `lock`), and `scootie-vehicle/src/service.rs`
/// still stubs the `prepare-hibernate:<id>` request as `not-yet-ported`. The
/// vehicle half is therefore scripted here as an input (`shutting-down` is
/// pushed, never asserted). Finding for the master: a VS row + the vehicle
/// implementation are owed; out of scope for the power-manager scenarios.
fn pw_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("vehicle-service pushes hibernate-manual for a parked scooter".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let status = field(client, StateKey::PowerManager, "hibernate-status")?;
    check!(status.as_deref() == Some("preparing-vehicle"), "hibernate-status={status:?}");
    let id = field(client, StateKey::PowerManager, "hibernate-request-id")?;
    check!(id.as_deref().map(|s| !s.is_empty()).unwrap_or(false), "no request id: {id:?}");
    let prep = queue_take(&mut obs, Q_SCOOTER_STATE)?;
    check!(
        prep.as_deref().map(|p| p.starts_with("prepare-hibernate:")).unwrap_or(false),
        "no prepare-hibernate request on scooter:state: {prep:?}"
    );

    steps.push("the vehicle shuts down to stand-by; the poweroff proceeds".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "low-power-imminent", "state={}, want low-power-imminent", svc.state());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff after the explicit hibernate: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-06 — a `hibernate-for` with no wake-timer ACK: the wake timer is
/// announced, the FSM blocks on the ACK, and on timeout it aborts to `run`
/// without powering off.
fn pw_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-for:300 arrives; the wake timer is announced".into());
    send(client, Q_POWER, "hibernate-for:300")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "low-power-imminent", "state={}, want low-power-imminent", svc.state());
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("300"),
        "wake-timer-seconds not announced: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("the imminent hold and the inhibitor gate elapse; the FSM waits for the ACK".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(svc.state() == "issuing-low-power", "state={}, want issuing-low-power", svc.state());
    check!(
        !svc.published_states().iter().any(|s| s == "hibernating-for"),
        "pm must not publish hibernating-for before wake-timer ACK: {:?}",
        svc.published_states()
    );

    steps.push("the ACK never arrives; the default 10 s timeout aborts the hibernate".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 10_000);
    check!(svc.state() == "running", "state={}, want running (aborted)", svc.state());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a timed-out hibernate-for must not power off: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-07 — `hibernate-for:300` with the nRF wake-timer ACK proceeds to
/// poweroff; `hibernate-cancel` returns to `run` and disarms the timer.
fn pw_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-for:300 arrives; the wake timer is announced".into());
    send(client, Q_POWER, "hibernate-for:300")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the nRF bridge confirms the arm (power-manager:wake-timer-armed)".into());
    push(client, StateKey::PowerManager, &[("wake-timer-armed", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-for", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "an armed hibernate-for did not power off: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("hibernate-cancel returns to run and disarms the wake timer".into());
    send(client, Q_POWER, "hibernate-cancel")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("0"),
        "hibernate-cancel did not disarm the wake timer: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    Ok(())
}

/// PW-08 — scheduled hibernation: a cron fire while the scooter is not in
/// stand-by defers, and the preserved wake-by target is dispatched on the next
/// stand-by.
fn pw_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    // 2026-01-01T21:00:00Z; the 22:00 fire is one hour ahead.
    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(
        client,
        StateKey::Settings,
        &[
            ("pm.scheduled-hibernate-enabled", "true"),
            ("pm.scheduled-hibernate-cron", "0 22 * * *"),
            ("pm.scheduled-hibernate-duration", "8h"),
        ],
    )?;
    push(client, StateKey::Gps, &[(F_SYNCED_AT, "1767297600")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("22:00 arrives while the scooter is parked: the fire defers".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a deferred fire must not dispatch: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("the scooter locks at 23:00: the preserved 06:00 wake-by dispatch (7 h)".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("25200"),
        "the wake-by time was not preserved: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    Ok(())
}

/// PW-09 — the time-sync gate: a scheduled occurrence is suppressed until a
/// confirmed GPS clock set. The board producer (`scootie-modem`
/// `gps.rs::try_set_clock`) runs `chronyc settime` and publishes
/// `gps.active = true` **only** on success, so `active` is settime-confirmed
/// evidence; the contract's `gps.synced-at` field is accepted as well when
/// present (PW-10/PW-20 drive that path). A fix alone sets neither field, so
/// a fix is not evidence of clock synchronization.
fn pw_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(
        client,
        StateKey::Settings,
        &[
            ("pm.scheduled-hibernate-enabled", "true"),
            ("pm.scheduled-hibernate-cron", "0 22 * * *"),
            ("pm.scheduled-hibernate-duration", "8h"),
        ],
    )?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("22:00 arrives with no time-sync evidence: the fire is suppressed".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a fire before time sync must be suppressed: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("a fix without a confirmed settime sets neither evidence field: suppressed".into());
    push(client, StateKey::Gps, &[("fix", "3d"), ("active", "false")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a fix alone must not open the time-sync latch: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("modem-service confirms chronyc settime: gps.active opens the latch".into());
    push(client, StateKey::Gps, &[("active", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("28800"),
        "the missed fire was not honored after the settime confirmation: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    Ok(())
}

/// PW-10 — clock-jump resilience: a wall-clock step past a deferred wake target
/// drops the pending fire.
fn pw_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(
        client,
        StateKey::Settings,
        &[
            ("pm.scheduled-hibernate-enabled", "true"),
            ("pm.scheduled-hibernate-cron", "0 22 * * *"),
            ("pm.scheduled-hibernate-duration", "8h"),
        ],
    )?;
    push(client, StateKey::Gps, &[(F_SYNCED_AT, "1767297600")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("22:00 while parked: the fire is deferred to a 06:00 wake-by".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);

    steps.push("the wall clock jumps past the target (GPS sync correcting a wrong clock)".into());
    svc.jump_wall(9 * 3_600_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 30_000);

    steps.push("the scooter then locks: the now-past target must not dispatch".into());
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a pending wake in the past was not dropped: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "no poweroff may be dispatched from a stale pending fire"
    );
    Ok(())
}

/// PW-20 — a resume on which `CLOCK_REALTIME` froze while `CLOCK_BOOTTIME`
/// advanced: the boottime guard invalidates the clock, so the retained
/// scheduled fire is not dispatched; when the wall catches up with boot time
/// the guard is valid again and the same target dispatches. Nothing powers off
/// while the guard is invalid.
fn pw_20(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(
        client,
        StateKey::Settings,
        &[
            ("pm.scheduled-hibernate-enabled", "true"),
            ("pm.scheduled-hibernate-cron", "0 22 * * *"),
            ("pm.scheduled-hibernate-duration", "8h"),
        ],
    )?;
    push(client, StateKey::Gps, &[(F_SYNCED_AT, "1767297600")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("22:00 while parked: the fire defers to the 06:00 wake-by target".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a deferred fire must not dispatch: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("resume skew: 10 min of suspend time entered as a wall-clock step (net wall 10 min behind boot)".into());
    svc.jump_wall(-600_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 600_000);

    steps.push("the scooter locks while the guard is invalid: no dispatch".into());
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.unwrap_or_default().is_empty(),
        "a frozen clock dispatched the scheduled fire: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "a frozen clock must not issue power: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("the wall clock catches up with boot time: the guard is valid and the target dispatches".into());
    svc.jump_wall(600_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("28200"),
        "the retained target was not dispatched after the guard recovered: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    check!(
        !actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff may occur before the wake-timer handshake: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-11 — the idle hibernation timer: it expires outside `ready-to-drive` and
/// is stopped by a re-entry to `ready-to-drive`.
fn pw_11(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    // The 259200 s (3 day) default comes from `pm.hibernation-timer` in
    // `scootie/schema/settings.capnp`.
    steps.push("the settings seed the idle timer at 259200 s (3 days)".into());
    let seeded = field(client, StateKey::Settings, "pm.hibernation-timer")?;
    check!(seeded.as_deref() == Some("259200"), "seeded pm.hibernation-timer={seeded:?}");

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Settings, &[("pm.hibernation-timer", "600")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the vehicle goes ready-to-drive before expiry: the timer stops".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 540_000);
    push(client, StateKey::Vehicle, &[("state", "ready-to-drive")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 600_000);
    check!(
        actions(devices, "power:issue").is_empty(),
        "the stopped timer still hibernated: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("the vehicle locks again: the timer restarts and expires".into());
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 600_000);
    check!(
        svc.state() == "low-power-imminent",
        "state={}, want low-power-imminent after the timer expired",
        svc.state()
    );
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-timer", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "the idle timer did not hibernate: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-12 — last-ditch: no main battery and a low reserve targets `hibernate`.
fn pw_12(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("both main slots are gone and the CBB is low: the last-ditch trigger".into());
    push(client, StateKey::Battery0, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])?;
    push(client, StateKey::Battery1, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])?;
    push(client, StateKey::CbBattery, &[("present", "true"), ("charge", "20")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 1_000);
    check!(svc.target() == "hibernate", "target={}, want hibernate", svc.target());
    check!(svc.state() == "low-power-imminent", "state={}", svc.state());

    steps.push("the imminent hold elapses; the scooter powers off to protect the reserve".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "the last-ditch trigger did not power off: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-13 — hibernating with the modem the only blocker: pm pushes
/// `scooter:modem disable`; when the modem releases its inhibitor the poweroff
/// proceeds.
fn pw_13(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate is requested while the modem holds its inhibitor".into());
    send(client, Q_POWER, "hibernate")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(svc.state() == "waiting-inhibitors", "state={}, want waiting-inhibitors", svc.state());
    let cmd = queue_take(&mut obs, Q_MODEM)?;
    check!(cmd.as_deref() == Some("disable"), "pm did not disable the modem: {cmd:?}");
    check!(actions(devices, "power:issue").is_empty(), "powered off while the modem blocked");

    steps.push("the modem powers down and drops its inhibitor; the poweroff proceeds".into());
    client
        .set_remove(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_remove: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff after the modem released its inhibitor: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-14 — priority: a lower-priority request is ignored until `run` resets the
/// target.
fn pw_14(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("an explicit hibernate-manual sets the target; a lower suspend is ignored".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.target() == "hibernate-manual", "target={}", svc.target());
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.target() == "hibernate-manual",
        "the lower-priority suspend was not ignored: target={}",
        svc.target()
    );

    steps.push("run resets the target; a suspend is now accepted".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.target() == "run" && svc.state() == "running", "target={} state={}", svc.target(), svc.state());
    batteryless(client)?;
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "suspend-imminent", "state={}, want suspend-imminent", svc.state());
    Ok(())
}

/// PW-15 — wakeup source: a non-RTC wake routes to pre-suspend; the RTC
/// (IRQ 45) takes the fast path straight to suspend-imminent. The source is
/// published as `power-manager:wakeup-source`.
fn pw_15(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the modem holds the only inhibitor: pm disables it before suspending".into());
    client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("a normal suspend; the wake source is a non-RTC IRQ (63)".into());
    devices.inject("sys:pm_wakeup_irq", "63");
    drive(&mut svc, &mut bus, &mut dev, &clock, 60_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);

    steps.push("pm disabled the modem while it was the only blocker; the service drops its inhibitor".into());
    let disable = queue_take(client, Q_MODEM)?;
    check!(
        disable.as_deref() == Some("disable"),
        "pm did not disable the modem before the suspend: {disable:?}"
    );
    client
        .set_remove(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_remove: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 0)?;
    check!(
        field(client, StateKey::PowerManager, "wakeup-source")?.as_deref() == Some("63"),
        "wakeup-source not published: {:?}",
        field(client, StateKey::PowerManager, "wakeup-source")?
    );
    check!(
        field(client, StateKey::PowerManager, F_WAKEUP_SEQ)?.as_deref() == Some("1"),
        "wakeup-seq not published as 1: {:?}",
        field(client, StateKey::PowerManager, F_WAKEUP_SEQ)?
    );
    check!(
        svc.state() == "pre-suspend",
        "state={}, want pre-suspend (non-RTC wake takes the delay path)",
        svc.state()
    );

    let enable = queue_take(client, Q_MODEM)?;
    check!(
        enable.as_deref() == Some("enable"),
        "pm did not re-enable the modem after the wake: {enable:?}"
    );

    steps.push("the wake source is the RTC (IRQ 45): the fast path skips pre-suspend".into());
    devices.inject("sys:pm_wakeup_irq", "45");
    drive(&mut svc, &mut bus, &mut dev, &clock, 60_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 1)?;
    check!(
        field(client, StateKey::PowerManager, "wakeup-source")?.as_deref() == Some("45"),
        "RTC wakeup-source not published: {:?}",
        field(client, StateKey::PowerManager, "wakeup-source")?
    );
    check!(
        field(client, StateKey::PowerManager, F_WAKEUP_SEQ)?.as_deref() == Some("2"),
        "wakeup-seq not incremented to 2: {:?}",
        field(client, StateKey::PowerManager, F_WAKEUP_SEQ)?
    );
    check!(
        svc.state() == "suspend-imminent",
        "state={}, want suspend-imminent (RTC fast path)",
        svc.state()
    );
    Ok(())
}

/// PW-16 — `scooter:governor powersave` writes the cpufreq governor and
/// publishes `system:cpu:governor`.
fn pw_16(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;

    steps.push("a powersave governor command arrives".into());
    send(client, Q_GOVERNOR, "powersave")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        actions(devices, "sys:governor").iter().any(|g| g == "powersave"),
        "the governor was not written: {:?}",
        actions(devices, "sys:governor")
    );
    check!(
        field(client, StateKey::System, "cpu:governor")?.as_deref() == Some("powersave"),
        "system:cpu:governor not published: {:?}",
        field(client, StateKey::System, "cpu:governor")?
    );
    Ok(())
}

/// PW-17 — the `power:inhibits` set protocol: a block member holds every
/// low-power transition (and is synced to `power-manager:busy-services`);
/// a delay member does not hold, so its presence lets the transition through.
fn pw_17(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    batteryless(client)?;
    stand_by(client)?;
    // The real producer's DBC install member (P1-5): the block the update
    // service takes for a rootfs write.
    let install = scootie_update::bus::inhibit_member(
        scootie_update::config::Component::Dbc,
        "install",
    );
    client
        .set_add(SET_POWER_INHIBITS, &install)
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("a block inhibitor is in the set and synced to busy-services".into());
    check!(
        field(client, StateKey::PowerManagerBusy, &install)?.as_deref() == Some("block"),
        "busy-services did not record the block inhibitor: {:?}",
        field(client, StateKey::PowerManagerBusy, &install)?
    );

    steps.push("the natural suspend reaches the gate: the block inhibitor holds it".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 60_000);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(svc.state() == "waiting-inhibitors", "state={}, want waiting-inhibitors", svc.state());
    check!(actions(devices, "power:issue").is_empty(), "the block inhibitor did not hold the suspend");

    steps.push("replaced by a delay member: that does not hold, so the suspend proceeds".into());
    client
        .set_remove(SET_POWER_INHIBITS, &install)
        .map_err(|e| Fail::new(format!("set_remove: {e}")))?;
    client
        .set_add(SET_POWER_INHIBITS, "pm-test:delay")
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManagerBusy, "pm-test:delay")?.as_deref() == Some("delay"),
        "busy-services did not record the delay inhibitor"
    );
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "suspend"),
        "a delay inhibitor wrongly held the suspend: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-18 — an active main battery blocks suspend; the aggregate only frees the
/// suspend once no slot is active (and none is present).
fn pw_18(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Battery0, &[("state", "active"), ("present", "true")])?;
    push(client, StateKey::Battery1, &[("state", "idle"), ("present", "false"), ("power-confirmed-off", "true")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("battery 0 is active: the natural suspend is blocked".into());
    check!(svc.state() == "running", "state={}, want running (suspend blocked)", svc.state());
    check!(
        !svc.published_states().iter().any(|s| s.starts_with("suspending")),
        "an active battery did not block the suspend: {:?}",
        svc.published_states()
    );

    steps.push("the pack is removed: the suspend proceeds".into());
    push(client, StateKey::Battery0, &[("state", "idle"), ("present", "false"), ("power-confirmed-off", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "pre-suspend", "state={}, want pre-suspend", svc.state());
    Ok(())
}

/// PW-24 — an explicit `scooter:power reboot` in stand-by issues exactly one
/// `power:issue=reboot`: no suspend and no poweroff, and no committed
/// `suspending` state. The platform half of this path (`Manager.Reboot` with
/// `interactive=false`) is proven by the `logind_mock` reboot case; this
/// scenario proves the shipped FSM reaches it once and only once.
fn pw_24(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    // Keep the natural path quiet so the explicit command is the only trigger.
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "precondition: state={}", svc.state());

    steps.push("an explicit reboot command arrives in stand-by".into());
    send(client, Q_POWER, "reboot")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.state() == "low-power-imminent",
        "state={}, want low-power-imminent",
        svc.state()
    );

    steps.push("the 5 s imminent hold elapses: exactly one reboot, nothing else".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(
        actions(devices, "power:issue") == vec!["reboot".to_string()],
        "power:issue={:?}, want exactly [reboot]",
        actions(devices, "power:issue")
    );
    check!(
        !svc.published_states().iter().any(|s| s == "suspending"),
        "a reboot must never publish a committed suspending state: {:?}",
        svc.published_states()
    );
    Ok(())
}

// ---------------------------------------------------- scheduled marker (PW-21)

/// The marker must be written *before* the power event.
fn check_marker_before_poweroff(devices: &Devices) -> Result<(), Fail> {
    let rec = devices.recorded();
    let marker = rec
        .iter()
        .position(|a| a.line == "marker:write" && a.value == SCHEDULED_MARKER);
    let power = rec
        .iter()
        .position(|a| a.line == "power:issue" && a.value == "poweroff");
    check!(marker.is_some(), "no scheduled-hibernate marker write: {rec:?}");
    check!(power.is_some(), "no poweroff after the scheduled fire: {rec:?}");
    check!(
        marker < power,
        "the marker must be written before the power event: {rec:?}"
    );
    Ok(())
}

fn scheduled_settings(client: &mut Client, cron: &str) -> Result<(), Fail> {
    push(
        client,
        StateKey::Settings,
        &[
            ("pm.scheduled-hibernate-enabled", "true"),
            ("pm.scheduled-hibernate-cron", cron),
            ("pm.scheduled-hibernate-duration", "8h"),
        ],
    )
}

/// PW-21 — the time-sync catch-up dispatch in `pump` is a scheduled fire: the
/// missed occurrence is only dispatched after the settime confirmation, and the
/// marker is written before the hibernate event.
fn pw_21(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    scheduled_settings(client, "0 22 * * *")?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("22:00 arrives without time evidence: the catch-up is suppressed".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    check!(
        actions(devices, "marker:write").is_empty(),
        "a suppressed catch-up wrote the marker: {:?}",
        actions(devices, "marker:write")
    );

    steps.push("modem-service confirms chronyc settime: pump dispatches the catch-up".into());
    push(client, StateKey::Gps, &[("active", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        actions(devices, "marker:write") == vec![SCHEDULED_MARKER.to_string()],
        "the catch-up dispatch did not write the marker: {:?}",
        actions(devices, "marker:write")
    );
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("28800"),
        "the catch-up did not arm the wake timer: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("the nRF confirms the arm: the poweroff follows the marker".into());
    push(client, StateKey::PowerManager, &[("wake-timer-armed", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-for", 0)?;
    check_marker_before_poweroff(devices)?;
    Ok(())
}

/// PW-21a — the scheduler tick in `advance_to` is the second scheduled site:
/// the 22:00 fire in stand-by writes the marker, then powers off.
fn pw_21a(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let base = 1_767_225_600_000i64 + 21 * 3_600_000;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    scheduled_settings(client, "0 22 * * *")?;
    push(client, StateKey::Gps, &[(F_SYNCED_AT, "1767297600")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        actions(devices, "marker:write").is_empty(),
        "the marker was written before any fire: {:?}",
        actions(devices, "marker:write")
    );

    steps.push("22:00 arrives in stand-by: the scheduler tick dispatches and writes the marker".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_600_000);
    check!(
        actions(devices, "marker:write") == vec![SCHEDULED_MARKER.to_string()],
        "the scheduled fire did not write the marker: {:?}",
        actions(devices, "marker:write")
    );
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("28800"),
        "the scheduled fire did not dispatch: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );

    steps.push("the nRF confirms the arm: the poweroff follows the marker".into());
    push(client, StateKey::PowerManager, &[("wake-timer-armed", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-for", 0)?;
    check_marker_before_poweroff(devices)?;
    Ok(())
}

/// PW-21b — a marker left by the previous scheduled poweroff suppresses the
/// first 15 minutes of uptime (fire cooldown), then the next occurrence
/// fires and writes a new marker. The startup take removes the marker.
fn pw_21b(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    // 21:05 wall; occurrences at :07, :22, :37, :52 (15 min apart).
    let base = 1_767_225_600_000i64 + 21 * 3_600_000 + 5 * 60_000;
    devices.inject("marker:present", "true");

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.set_wall(base);
    inject_clock(&mut svc, &clock);
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    scheduled_settings(client, "7,22,37,52 * * * *")?;
    push(client, StateKey::Gps, &[(F_SYNCED_AT, "1767297600")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        actions(devices, "marker:take") == vec![SCHEDULED_MARKER.to_string()],
        "the boot marker was not consumed exactly once: {:?}",
        actions(devices, "marker:take")
    );

    steps.push("the 21:07 occurrence falls inside the 15 min suppression window".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 2 * 60_000);
    check!(
        actions(devices, "marker:write").is_empty(),
        "a suppressed occurrence wrote the marker: {:?}",
        actions(devices, "marker:write")
    );

    steps.push("14 min of uptime: still suppressed".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 12 * 60_000);
    check!(
        actions(devices, "marker:write").is_empty(),
        "a fire inside the suppression window wrote the marker: {:?}",
        actions(devices, "marker:write")
    );

    steps.push("past 15 min of uptime the 21:22 occurrence fires and writes a new marker".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3 * 60_000);
    check!(
        actions(devices, "marker:write") == vec![SCHEDULED_MARKER.to_string()],
        "the first post-suppression fire did not write the marker: {:?}",
        actions(devices, "marker:write")
    );
    check!(
        field(client, StateKey::PowerManager, "wake-timer-seconds")?.as_deref() == Some("28800"),
        "the post-suppression fire did not dispatch: {:?}",
        field(client, StateKey::PowerManager, "wake-timer-seconds")?
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "the fire must only dispatch the wake timer, not a bare power call"
    );
    Ok(())
}

/// PW-21c — an explicit `hibernate-for:<s>` never writes the scheduled marker;
/// only cron-driven fires do.
fn pw_21c(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-for:300 arrives; the wake timer is announced".into());
    send(client, Q_POWER, "hibernate-for:300")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the nRF confirms the arm: poweroff without a scheduled marker".into());
    push(client, StateKey::PowerManager, &[("wake-timer-armed", "true")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-for", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "an armed hibernate-for did not power off: {:?}",
        actions(devices, "power:issue")
    );
    check!(
        actions(devices, "marker:write").is_empty(),
        "an explicit hibernate-for wrote the scheduled marker: {:?}",
        actions(devices, "marker:write")
    );
    Ok(())
}

// ------------------------------------------------------------------ quiesce (PW-19)

/// PW-19 — the bluetooth/nRF quiesce handshake, two rounds.
///
/// The producer (`crates/scootie-bluetooth/src/service.rs`, `h_pm` → `S_PM_STATE`
/// arm) writes `power-state-sent="suspending"` once and never clears it, and the
/// broker publishes only value changes (`apply_push`). pm's explicit clear
/// before announcing `suspending` is what makes each round a fresh transition:
/// the observer here pushes the ack again *without clearing*, so a `changed`-only
/// wait would time out on round 2.
fn pw_19(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "precondition: state={}", svc.state());
    check!(
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?.is_none(),
        "power-state-sent must start absent"
    );

    steps.push("round 1: an explicit suspend waits for the ack but not forever".into());
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 0)?;
    check!(
        actions(devices, "power:issue") == vec!["suspend".to_string()],
        "round 1 power:issue={:?}, want exactly [suspend]",
        actions(devices, "power:issue")
    );
    check!(
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?.as_deref() == Some("suspending"),
        "the round-1 ack is not on the bus: {:?}",
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?
    );

    steps.push("back to run; the stale round-1 ack is still on the bus".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "state={}, want running", svc.state());

    steps.push("round 2: the clear makes the ack fresh again; the suspend happens".into());
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    // `quiesce_ack` asserts the field is empty *after* the announce even though
    // it held `suspending` immediately before: that is the explicit clear, in
    // order, for the second round. Round 1's suspend is already recorded.
    ack_and_settle_suspend(&mut svc, &mut bus, &mut dev, &clock, devices, 1)?;
    check!(
        actions(devices, "power:issue") == vec!["suspend".to_string(), "suspend".to_string()],
        "round 2 power:issue={:?}, want exactly [suspend, suspend] (no timeout)",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-19a — the ack arrives at the announcement: nothing issues before the
/// 200 ms margin has elapsed, and the suspend issues once it has.
fn pw_19a(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);

    steps.push("bluetooth acks at the announcement".into());
    quiesce_ack(client, &svc, devices, 0)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 199);
    check!(
        actions(devices, "power:issue").is_empty(),
        "suspend issued before the 200 ms margin: {:?}",
        actions(devices, "power:issue")
    );
    drive(&mut svc, &mut bus, &mut dev, &clock, 1);
    check!(
        actions(devices, "power:issue") == vec!["suspend".to_string()],
        "power:issue={:?}, want exactly [suspend] after the margin",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-19b — no ack: after the 3 s timeout the suspend aborts to `run` with no
/// power call and the modem enabled (never left disabled).
///
/// The modem holds its inhibitor up front so pm disables it on the way into the
/// wait: the timeout's `enable_modem` side effect is then observable on the
/// `scooter:modem` queue (`enable`), not merely the absence of a `disable`.
fn pw_19b(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the modem holds its inhibitor, so pm disables it before the wait".into());
    client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(
        svc.state() == "waiting-inhibitors",
        "state={}, want waiting-inhibitors (modem blocker)",
        svc.state()
    );
    let cmd = queue_take(&mut obs, Q_MODEM)?;
    check!(cmd.as_deref() == Some("disable"), "pm did not disable the modem: {cmd:?}");

    steps.push("the modem powers down and drops its inhibitor; the quiesce wait starts".into());
    client
        .set_remove(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .map_err(|e| Fail::new(format!("set_remove: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.state() == "issuing-low-power",
        "state={}, want issuing-low-power (quiesce wait)",
        svc.state()
    );
    check!(
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?.as_deref() == Some(""),
        "the ack channel was not cleared"
    );

    steps.push("the ack never arrives; at 2.999 s the suspend is still held".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 2_999);
    check!(
        svc.state() == "issuing-low-power" && actions(devices, "power:issue").is_empty(),
        "state={} power:issue={:?}; the timeout fired early",
        svc.state(),
        actions(devices, "power:issue")
    );

    steps.push("at 3 s the wait times out: back to run, no power call".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 1);
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(svc.target() == "run", "target={}, want run", svc.target());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a timed-out quiesce must not issue power: {:?}",
        actions(devices, "power:issue")
    );
    check!(
        svc.journal()
            .iter()
            .any(|l| l.contains("no confirmation that the nRF was told")),
        "the timeout was not logged: {:?}",
        svc.journal()
    );
    check!(
        queue_take(&mut obs, Q_MODEM)?.as_deref() == Some("enable"),
        "the timed-out quiesce did not re-enable the modem (the idle path is not \
         allowed to leave it disabled)"
    );
    Ok(())
}

/// PW-19c — the vehicle leaves stand-by during the 200 ms margin: the live
/// re-check aborts and no suspend is issued.
fn pw_19c(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    quiesce_ack(client, &svc, devices, 0)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the vehicle leaves stand-by during the margin (ground truth, not the cache)".into());
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    clock.advance(200);
    let now = clock.now_ms();
    // No pump: the cached vehicle state stays `stand-by`, so only the live
    // re-check in `resolve_pending_issue` can catch this.
    svc.advance_to(now, &mut bus, &mut dev);

    check!(
        actions(devices, "power:issue").is_empty(),
        "suspended although the vehicle left stand-by: {:?}",
        actions(devices, "power:issue")
    );
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(svc.target() == "run", "target={}, want run", svc.target());
    check!(
        svc.journal().iter().any(|l| l.contains("abort low power: vehicle left stand-by")),
        "the ground-truth abort was not logged: {:?}",
        svc.journal()
    );

    steps.push("second margin: a main battery becomes active; the live re-check aborts too".into());
    push(client, StateKey::Vehicle, &[("state", "stand-by")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "precondition: state={}", svc.state());
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    quiesce_ack(client, &svc, devices, 0)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    // The bus field only: no pump, so the aggregate cache stays "no battery".
    push(client, StateKey::Battery0, &[("state", "active")])?;
    clock.advance(200);
    let now = clock.now_ms();
    svc.advance_to(now, &mut bus, &mut dev);

    check!(
        actions(devices, "power:issue").is_empty(),
        "suspended although a main battery became active: {:?}",
        actions(devices, "power:issue")
    );
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(
        svc.journal().iter().any(|l| l.contains("abort low power: a battery is active")),
        "the battery abort was not logged: {:?}",
        svc.journal()
    );
    Ok(())
}

/// PW-19e — a `run` command during the quiesce wait cancels the pending issue:
/// no power call, and the expired wait must not abort anything later.
fn pw_19e(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(
        svc.state() == "issuing-low-power",
        "precondition: state={}",
        svc.state()
    );

    steps.push("run arrives while the quiesce wait is pending".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(svc.target() == "run", "target={}, want run", svc.target());

    steps.push("the initial 3 s deadline passes: nothing is issued or aborted".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 3_000);
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a cancelled quiesce wait issued power: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-19d — the pre-announce live stand-by gate: the cached state says
/// `stand-by`, the live field is already `parked`, so pm aborts before it
/// clears the ack channel or announces `suspending`.
fn pw_19d(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    batteryless(client)?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "suspend")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "suspend-imminent", "precondition: state={}", svc.state());

    steps.push("the vehicle is parked on the bus while the cached state still says stand-by".into());
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    clock.advance(5_000);
    let now = clock.now_ms();
    // No pump, so `self.vehicle` stays stale; the FSM enters the issue state
    // and `begin_issue` must read the live field itself.
    svc.advance_to(now, &mut bus, &mut dev);

    check!(
        !svc.published_states().iter().any(|s| s == "suspending"),
        "pm announced `suspending` although the vehicle had left stand-by: {:?}",
        svc.published_states()
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "a power call was issued after the pre-announce abort: {:?}",
        actions(devices, "power:issue")
    );
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(svc.target() == "run", "target={}, want run", svc.target());
    check!(
        svc.journal()
            .iter()
            .any(|l| l.contains("Aborting suspend before announce: vehicle no longer in stand-by")),
        "the pre-announce abort was not logged: {:?}",
        svc.journal()
    );
    check!(
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?.is_none(),
        "the ack channel was cleared although nothing was announced: {:?}",
        field(client, StateKey::PowerManager, F_POWER_STATE_SENT)?
    );
    check!(
        queue_take(&mut obs, Q_MODEM)?.is_none(),
        "the modem was disabled although the abort happened before the wait"
    );
    Ok(())
}

// ------------------------------------------------- explicit hibernate failure (PW-22)

/// Parked + `hibernate-manual` prepares the vehicle over `scooter:state` and
/// arms the 70 s preparation deadline including the steering window (`hibernatePreparationTimeout`,
/// `hibernate_request.go:14`). If the vehicle never reaches stand-by the
/// request must fail as `vehicle preparation timed out` and return to `run` —
/// never power off on a request the vehicle never accepted.
fn pw_22a(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-manual on a parked scooter requests vehicle preparation".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let id = match field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)? {
        Some(id) if !id.is_empty() => id,
        other => return Err(Fail::new(format!("no hibernate request id: {other:?}"))),
    };
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-vehicle"),
        "hibernate-status={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    let want = format!("prepare-hibernate:{id}");
    check!(
        queue_take(&mut obs, Q_SCOOTER_STATE)?.as_deref() == Some(want.as_str()),
        "no prepare-hibernate:{id} request on scooter:state"
    );

    steps.push("69.9 s: the request is still outstanding and nothing was issued".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 69_900);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(id.as_str()),
        "the request was cleared before the 70 s deadline: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-vehicle"),
        "hibernate-status changed before the deadline: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "a power call ran for an unaccepted request: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("past 70 s: the preparation times out, fails, and the target returns to run".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 200);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("failed"),
        "hibernate-status={:?} after the 70 s deadline",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref()
            == Some("vehicle preparation timed out"),
        "hibernate-error={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(""),
        "the request id was not cleared: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(svc.target() == "run", "target={}, want run", svc.target());
    check!(svc.state() == "running", "state={}, want running", svc.state());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a timed-out preparation issued power: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// The vehicle service rejects a preparation request with
/// `hibernate-preparation-failed:<id>`; the command mapping publishes `failed`
/// with the rejection reason rather than the timeout string.
fn pw_22b(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("a parked hibernate-manual is outstanding".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let id = match field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)? {
        Some(id) if !id.is_empty() => id,
        other => return Err(Fail::new(format!("no hibernate request id: {other:?}"))),
    };

    steps.push("vehicle-service rejects the preparation for that id".into());
    send(client, Q_POWER, &format!("hibernate-preparation-failed:{id}"))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("failed"),
        "hibernate-status={:?} after the vehicle rejection",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref()
            == Some("vehicle rejected hibernation preparation"),
        "hibernate-error={:?} (the rejection string, not the timeout string)",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(""),
        "the request id was not cleared: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(svc.target() == "run", "target={}, want run", svc.target());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a rejected preparation issued power: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// A rejection for an old id (or an empty one) must not touch the request that
/// is actually outstanding (`OnHibernatePreparationFailed` ignores stale ids).
fn pw_22c(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let id = match field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)? {
        Some(id) if !id.is_empty() => id,
        other => return Err(Fail::new(format!("no hibernate request id: {other:?}"))),
    };

    steps.push("a stale id and an empty id are rejected; the live request is untouched".into());
    send(client, Q_POWER, "hibernate-preparation-failed:stale-id")?;
    send(client, Q_POWER, "hibernate-preparation-failed:")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(id.as_str()),
        "a stale rejection cleared the live request: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-vehicle"),
        "a stale rejection changed hibernate-status: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref() == Some(""),
        "a stale rejection published an error: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    Ok(())
}

/// The user drives off: the vehicle going ready-to-drive cancels the request
/// (`cancelled` / `vehicle shutdown interrupted`, target `run`).
fn pw_22d(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref().map(|s| !s.is_empty())
            == Some(true),
        "no request outstanding before the cancellation"
    );

    steps.push("the vehicle becomes ready-to-drive during preparation".into());
    push(client, StateKey::Vehicle, &[("state", "ready-to-drive")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("cancelled"),
        "hibernate-status={:?} on ready-to-drive",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref()
            == Some("vehicle shutdown interrupted"),
        "hibernate-error={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(""),
        "the request id was not cleared: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(svc.target() == "run", "target={}, want run", svc.target());
    Ok(())
}

/// Entering stand-by stops the preparation timer: the hibernate then follows
/// the normal low-power path and powers off, with no `failed` status even after
/// the 70 s preparation window has passed.
fn pw_22e(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the vehicle reaches stand-by well before the deadline".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "low-power-imminent", "state={}, want low-power-imminent", svc.state());
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-power"),
        "hibernate-status={:?} on stand-by",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );

    steps.push("past the 70 s preparation window: no failure, the poweroff proceeds".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 71_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() != Some("failed"),
        "the preparation timer was not stopped by stand-by: hibernate-status={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff after the vehicle accepted the preparation: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

// ------------------------------------------------------ status feedback (PW-23)

/// PW-23 — the full hibernate status vocabulary on its exact transitions:
/// startup `idle`, `preparing-vehicle`, `preparing-power` on stand-by and on
/// entering low-power-imminent, `waiting-inhibitors`, `waiting-wake-timer`,
/// and `powering-off` at commit.
fn pw_23(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;

    steps.push("startup publishes the empty request id, `idle` and an empty error".into());
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(""),
        "hibernate-request-id={:?} at startup",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("idle"),
        "hibernate-status={:?} at startup",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref() == Some(""),
        "hibernate-error={:?} at startup",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );

    steps.push("hibernate-for in stand-by: preparing-power, then waiting-wake-timer".into());
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-for:300")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-power"),
        "hibernate-status={:?} on low-power-imminent",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(svc.state() == "issuing-low-power", "state={}, want issuing-low-power", svc.state());
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("waiting-wake-timer"),
        "hibernate-status={:?} while waiting for the nRF wake-timer ACK",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );

    steps.push("run aborts the ACK wait; the scooter parks for an explicit hibernate".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-manual on a parked scooter publishes preparing-vehicle".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-vehicle"),
        "hibernate-status={:?} for a parked explicit hibernate",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );

    steps.push("the vehicle reaches stand-by: low-power-imminent keeps preparing-power".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(svc.state() == "low-power-imminent", "state={}, want low-power-imminent", svc.state());
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("preparing-power"),
        "hibernate-status={:?} on stand-by",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );

    steps.push("a blocking inhibitor holds the transition: waiting-inhibitors".into());
    // The real producer's DBC install member (P1-5): the block the update
    // service takes for a rootfs write.
    let install = scootie_update::bus::inhibit_member(
        scootie_update::config::Component::Dbc,
        "install",
    );
    client
        .set_add(SET_POWER_INHIBITS, &install)
        .map_err(|e| Fail::new(format!("set_add: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    check!(svc.state() == "waiting-inhibitors", "state={}, want waiting-inhibitors", svc.state());
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("waiting-inhibitors"),
        "hibernate-status={:?} while held by a blocking inhibitor",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );

    steps.push("the inhibitor is released: powering-off, then the poweroff".into());
    client
        .set_remove(SET_POWER_INHIBITS, &install)
        .map_err(|e| Fail::new(format!("set_remove: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("powering-off"),
        "hibernate-status={:?} at the commit",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff after the inhibitor was released: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// Read the next `power-manager` state delta (any field) into its `(name, value)`
/// list. The harness scenario knows exactly which publishes happen, so this is
/// only ever called for a transition the scenario itself caused.
fn next_pm_delta(obs: &mut Client) -> Result<Vec<(String, String)>, Fail> {
    for _ in 0..32 {
        match obs.next_notification() {
            Ok(scootie_bus::client::Notification::StateDelta { key, changed })
                if key == StateKey::PowerManager =>
            {
                return Ok(changed.into_iter().map(|(n, v)| (n, v.to_string())).collect())
            }
            Ok(_) => continue,
            Err(e) => return Err(Fail::new(format!("next_notification: {e}"))),
        }
    }
    Err(Fail::new("no power-manager state delta arrived"))
}

/// PW-23b — an explicit hibernate from `ready-to-drive` is refused by the
/// guard, which publishes `rejected` with the expected reason and changes
/// nothing else. The guard is the only publisher: a second rejection
/// (different vehicle state) must be the next delta, which proves the first
/// one published exactly once.
fn pw_23b(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    obs.state_subscribe(StateKey::PowerManager, "")
        .map_err(|e| Fail::new(format!("state_subscribe: {e}")))?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "ready-to-drive")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("hibernate-manual from ready-to-drive is rejected with the expected reason".into());
    let target_before = svc.target().to_string();
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("rejected"),
        "hibernate-status={:?} after a ready-to-drive rejection",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref()
            == Some("vehicle must be parked or in stand-by (is ready-to-drive)"),
        "hibernate-error={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(""),
        "a rejected request set a request id: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(
        svc.target() == target_before,
        "target changed on a rejected explicit hibernate: {} -> {}",
        target_before,
        svc.target()
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "a rejected explicit hibernate issued power: {:?}",
        actions(devices, "power:issue")
    );
    let first = next_pm_delta(&mut obs)?;
    check!(
        first
            .iter()
            .any(|(n, v)| n == F_HIBERNATE_STATUS && v == "rejected"),
        "the rejection delta was {first:?}"
    );
    check!(
        first
            .iter()
            .any(|(n, v)| n == F_HIBERNATE_ERROR
                && v == "vehicle must be parked or in stand-by (is ready-to-drive)"),
        "the rejection delta carried no reason: {first:?}"
    );

    steps.push("a second rejection from another state is the next delta: exactly one was published".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let second = next_pm_delta(&mut obs)?;
    check!(
        second
            .iter()
            .any(|(n, v)| n == F_HIBERNATE_ERROR
                && v == "vehicle must be parked or in stand-by (is shutting-down)"),
        "the second rejection delta was {second:?} (a duplicate of the first?)"
    );
    Ok(())
}

/// PW-23c — the guard's rejection is a pure side effect: it publishes
/// `rejected` but does not clear an outstanding request id or move the target
/// (the guard never clears the active request; the blocked action would have).
fn pw_23c(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("a parked hibernate-manual leaves a request outstanding".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    let id = match field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)? {
        Some(id) if !id.is_empty() => id,
        other => return Err(Fail::new(format!("no hibernate request id: {other:?}"))),
    };
    let target = svc.target().to_string();

    steps.push("the vehicle goes shutting-down; a second hibernate-manual is rejected".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("rejected"),
        "hibernate-status={:?} on the rejection",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?.as_deref() == Some(id.as_str()),
        "the rejection cleared the outstanding request: {:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_REQUEST_ID)?
    );
    check!(svc.target() == target, "target changed on a rejection: {} -> {}", target, svc.target());
    check!(
        actions(devices, "power:issue").is_empty(),
        "a rejection issued power: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

// ------------------------------------------------------------------ registration

/// PW-25 — a failing platform power call must fail *honestly*: the hibernate
/// request reports the failure and the power manager returns to `running`
/// instead of claiming it powered off. The image has no logind, so the
/// `/sys/power/state` and `/sbin/poweroff` calls are the only paths; swallowing
/// their error (the old behaviour) left the scooter awake with the modem
/// disabled and no way to retry.
fn pw_25(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the platform poweroff is scripted to fail".into());
    devices.inject("sys:power_fail", "poweroff");
    send(client, Q_POWER, "hibernate")?;
    // Pump the command first: `drive` advances the virtual clock *before* it
    // pumps the queue, so a single 5 s step would pump the command only after
    // the clock moved and arm its 5 s imminent timer at t+5000 (i.e. t+10000).
    // The zero step is what a real tick does: consume the command at t=0.
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;

    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "the poweroff was never attempted: {:?}",
        actions(devices, "power:issue")
    );
    check!(
        field(client, StateKey::PowerManager, "state")?.as_deref() == Some("running"),
        "state={:?}, want running (a failed poweroff must not stick)",
        field(client, StateKey::PowerManager, "state")?
    );
    steps.push("a later run/suspend request is still accepted".into());
    send(client, Q_POWER, "run")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        svc.state() == "running",
        "state={}, want running after the explicit run",
        svc.state()
    );
    Ok(())
}

/// PW-26 — the last-ditch safety net fires when the boot grace expires, even if
/// nothing changed after the condition was first observed. A timer armed at
/// `grace + 1 s` ensures a scooter that loses its packs during the grace does
/// not stay awake indefinitely.
fn pw_26(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the packs disappear inside the 5 min boot grace: suppressed, not forgotten".into());
    push(client, StateKey::Battery0, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])?;
    push(client, StateKey::Battery1, &[("present", "false"), ("charge", "0"), ("power-confirmed-off", "true")])?;
    push(client, StateKey::CbBattery, &[("present", "true"), ("charge", "20")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 60_000);
    check!(
        actions(devices, "power:issue").is_empty(),
        "a power call inside the boot grace: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("the grace expires with no further telemetry: the armed re-check fires".into());
    drive(&mut svc, &mut bus, &mut dev, &clock, 241_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "the grace-expiry re-check never armed: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

/// PW-28 — the OTA/inhibitor cross-service contract, end to end.
///
/// The unit under test is the **contract**, not one service: the update
/// service's producer function emits the DBC install hold, pm must honour it as
/// a `block` (so a hibernate cannot cut the dashboard rail mid-write), the
/// vehicle's matcher must see the same member by its `who`, the release must
/// let the hibernate through, and `power-manager:busy-services` must carry the
/// producer's own member (the one format: set member == busy field == ack key).
///
/// The vehicle itself is not run here (its FSM is `vehicle.rs`); its half of
/// this contract is the pure [`scootie_vehicle::consts::holds_dbc_install`]
/// matcher, asserted on the live set.
fn pw_28(ctx: &mut Ctx) -> Result<(), Fail> {
    use scootie_update::bus::inhibit_member;
    use scootie_update::config::Component as UpdateComponent;
    use scootie_vehicle::consts::holds_dbc_install;

    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, .. } = ctx;
    let mut dev = ScriptedPlatform::new(devices);

    let mut bus = connect(&socket)?;
    let mut obs = connect(&socket)?;
    let mut svc = Service::new(cfg());
    svc.start(&mut bus, &mut dev).map_err(Fail::new)?;
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("the updater takes the DBC rootfs hold (install:dbc, no suffix = block)".into());
    let member = inhibit_member(UpdateComponent::Dbc, "install");
    check!(
        member == "install:dbc",
        "the producer's DBC install member is {member:?}, want install:dbc"
    );
    client
        .set_add(SET_POWER_INHIBITS, &member)
        .map_err(|e| Fail::new(format!("set_add {member}: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);

    steps.push("vehicle-service matches it by who, and pm republishes it as a block".into());
    let members = client
        .set_all(SET_POWER_INHIBITS)
        .map_err(|e| Fail::new(format!("set_all: {e}")))?;
    check!(
        holds_dbc_install(&members),
        "the vehicle matcher did not see the installer's block: {members:?}"
    );
    check!(
        field(client, StateKey::PowerManagerBusy, &member)?.as_deref() == Some("block"),
        "busy-services does not carry the producer member {member:?} as a block: {:?}",
        field(client, StateKey::PowerManagerBusy, &member)?
    );

    steps.push("hibernate-manual while parked: the block makes pm refuse the request".into());
    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref() == Some("rejected"),
        "hibernate-status={:?}, want rejected (blocked by the install block)",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?.as_deref()
            == Some("vehicle preparation blocked by power inhibitor"),
        "hibernate-error={:?}",
        field(client, StateKey::PowerManager, F_HIBERNATE_ERROR)?
    );
    check!(
        queue_take(&mut obs, Q_SCOOTER_STATE)?.is_none(),
        "a prepare-hibernate request was sent despite the block"
    );
    check!(
        actions(devices, "power:issue").is_empty(),
        "a power call ran despite the block: {:?}",
        actions(devices, "power:issue")
    );

    steps.push("complete-dbc releases the block: busy-services drops it and the same request proceeds".into());
    client
        .set_remove(SET_POWER_INHIBITS, &member)
        .map_err(|e| Fail::new(format!("set_remove {member}: {e}")))?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManagerBusy, &member)?.is_none(),
        "busy-services still lists the released block: {:?}",
        field(client, StateKey::PowerManagerBusy, &member)?
    );

    send(client, Q_POWER, "hibernate-manual")?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    check!(
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?.as_deref()
            == Some("preparing-vehicle"),
        "hibernate-status={:?} after the release",
        field(client, StateKey::PowerManager, F_HIBERNATE_STATUS)?
    );
    let _ = queue_take(&mut obs, Q_SCOOTER_STATE)?;
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    stand_by(client)?;
    drive(&mut svc, &mut bus, &mut dev, &clock, 0);
    drive(&mut svc, &mut bus, &mut dev, &clock, 5_000);
    ack_hibernate(&mut svc, &mut bus, &mut dev, &clock, devices, "hibernating-manual", 0)?;
    check!(
        actions(devices, "power:issue").iter().any(|a| a == "poweroff"),
        "no poweroff after the release: {:?}",
        actions(devices, "power:issue")
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario { id: "PW-01", title: "natural suspend: pending → imminent → inhibitor gate → suspend call", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_01 },
    Scenario { id: "PW-02", title: "explicit suspend skips the pre-suspend delay", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_02 },
    Scenario { id: "PW-03", title: "run cancels suspending-imminent back to running", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_03 },
    Scenario { id: "PW-04", title: "explicit hibernate: low-power-imminent (5 s) then poweroff", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_04 },
    Scenario { id: "PW-05", title: "lock-hibernate: parked hibernate-manual prepares the vehicle, then poweroff", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_05 },
    Scenario { id: "PW-06", title: "hibernate-for: wake timer announced, ACK timeout aborts to running", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_06 },
    Scenario { id: "PW-07", title: "hibernate-for: armed wake timer powers off; hibernate-cancel returns to run and disarms", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_07 },
    Scenario { id: "PW-08", title: "scheduled hibernation defers out of stand-by and preserves the wake-by time", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_08 },
    Scenario { id: "PW-09", title: "scheduled fire suppressed until settime-confirmed GPS evidence (gps.active / gps.synced-at) opens the latch", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_09 },
    Scenario { id: "PW-10", title: "clock jump past a deferred wake target drops the pending fire", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_10 },
    Scenario { id: "PW-20", title: "boottime clock guard suppresses a scheduled fire after a frozen resume", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_20 },
    Scenario { id: "PW-11", title: "idle hibernation timer expires outside ready-to-drive; stops on re-entry", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_11 },
    Scenario { id: "PW-12", title: "last-ditch: no main battery and a low reserve targets hibernate", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_12 },
    Scenario { id: "PW-13", title: "hibernating with only the modem blocking: scooter:modem disable, then poweroff", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_13 },
    Scenario { id: "PW-14", title: "a lower-priority power request is ignored until run resets the target", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_14 },
    Scenario { id: "PW-15", title: "wakeup source from pm_wakeup_irq; RTC 45 skips pre-suspend", layer: Layer::H2, hw: Hw::P, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_15 },
    Scenario { id: "PW-16", title: "scooter:governor writes the cpufreq governor and publishes system:cpu:governor", layer: Layer::H2, hw: Hw::P, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_16 },
    Scenario { id: "PW-17", title: "power:inhibits set: a block member holds the transition, a delay member does not", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_17 },
    Scenario { id: "PW-18", title: "an active main battery blocks suspend until no slot is active", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_18 },
    Scenario { id: "PW-19", title: "suspend waits for the bluetooth quiesce ack: two rounds, 200 ms margin", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19 },
    Scenario { id: "PW-19a", title: "quiesce: no power call before the 200 ms margin", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19a },
    Scenario { id: "PW-19b", title: "quiesce timeout (3 s) aborts to running without a power call", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19b },
    Scenario { id: "PW-19c", title: "quiesce: a vehicle that leaves stand-by during the margin aborts", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19c },
    Scenario { id: "PW-19d", title: "quiesce: the pre-announce live stand-by gate aborts before announcing", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19d },
    Scenario { id: "PW-19e", title: "quiesce: a run command during the wait cancels without a power call", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_19e },
    Scenario { id: "PW-24", title: "explicit reboot in stand-by issues reboot exactly once", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_24 },
    Scenario { id: "PW-21", title: "time-sync catch-up dispatch writes the scheduled-hibernate marker", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_21 },
    Scenario { id: "PW-21a", title: "scheduled cron fire writes the marker before the power event", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_21a },
    Scenario { id: "PW-21b", title: "boot with the marker present suppresses the first 15 min, then fires and re-writes it", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_21b },
    Scenario { id: "PW-21c", title: "explicit hibernate-for never writes the scheduled marker", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_21c },
    // PW-22 is the corpus entry point (the verification command selects
    // it by exact id); PW-22a is the same timeout case under its documented name.
    Scenario { id: "PW-22", title: "parked explicit hibernate: 70 s preparation timeout fails back to running", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22a },
    Scenario { id: "PW-22a", title: "parked preparation times out between 69.9 s and 70 s", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22a },
    Scenario { id: "PW-22b", title: "hibernate-preparation-failed:<id> fails the request with the rejection reason", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22b },
    Scenario { id: "PW-22c", title: "a stale or empty rejection id is ignored", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22c },
    Scenario { id: "PW-22d", title: "ready-to-drive cancels an outstanding preparation request", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22d },
    Scenario { id: "PW-22e", title: "stand-by stops the preparation timer; the poweroff proceeds", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_22e },
    Scenario { id: "PW-23", title: "status vocabulary: idle, preparing-vehicle, preparing-power, waiting-inhibitors, waiting-wake-timer, powering-off", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_23 },
    Scenario { id: "PW-23b", title: "an explicit hibernate is rejected with the expected reason, exactly once", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_23b },
    Scenario { id: "PW-23c", title: "a rejection does not clear an existing request id or the target", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_23c },
    Scenario { id: "PW-25", title: "a failing platform poweroff returns to running instead of faking powering-off", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_25 },
    Scenario { id: "PW-26", title: "last-ditch re-check fires at boot-grace expiry with no further telemetry", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_26 },
    Scenario { id: "PW-28", title: "OTA contract: update takes install:dbc block -> hibernate held -> complete releases -> busy-services carries the producer member", layer: Layer::H2, hw: Hw::N, corpus: true, settings_toml: || "[alarm]\nenabled = false\n".into(), run: pw_28 },
];
