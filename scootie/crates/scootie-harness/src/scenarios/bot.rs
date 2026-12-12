//! BOT-02/04/05 + UI-01 — the dashboard.
//!
//! The unit under test is `scootie_ui::Service`, driven in-process against the
//! real `scootie-broker` process (with its own bus client), the harness
//! `Devices` facade standing in for the panel, and the harness virtual clock
//! standing in for time — so the boot contract (the cluster is the first frame,
//! exactly once) and the 5 s / 30 s hop-on timers are exercised without a
//! single wall-clock sleep. Nothing about the system under test is mocked: the
//! dashboard is its own code, the bus is a real process, and every panel action
//! it claims is read back out of the device record.
//!
//! `BOT-06` (UI from RAM; Valhalla/map data on demand) is a target-only check
//! with no host-side form and is not registered here; the first-frame timing is
//! a hardware check — this file asserts the ordering, never a fabricated figure.
//!
//! `UI-01` exercises the hop-on combo learn, commit, lock, and unlock flow.
//!
//! The `scooter:hop-on` commands are asserted through the service's own journal
//! (`queue:scooter:hop-on=engage`), the same seam the vehicle scenarios use for
//! `scooter:governor` — the broker has no non-blocking queue receive
//! (`deadline 0` means "wait up to an hour", not "poll").

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use scootie_ui::settings::HOP_ON_COMBO;
use scootie_ui::{Display, DisplayError, HopOnMode, HopOnResult, Phase, Screen, Service, Token};

use crate::check;
use crate::devices::{DeviceAction, Devices};
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

const Q_HOP_ON: &str = "scooter:hop-on";

// ------------------------------------------------------------------ scripted panel

/// The panel backend over the harness `Devices` stub. Every panel action the
/// service performs is recorded, so a claim it makes is read back out of the
/// device record (the `ScriptedHw` pattern of the vehicle scenarios).
struct ScriptedDisplay<'a> {
    dev: &'a Devices,
}

impl Display for ScriptedDisplay<'_> {
    fn first_frame(&mut self) -> Result<(), DisplayError> {
        self.dev.record("display:frame", "1");
        Ok(())
    }
    fn blackout(&mut self) -> Result<(), DisplayError> {
        self.dev.record("display:blackout", "1");
        Ok(())
    }
    fn backlight(&mut self, on: bool) -> Result<(), DisplayError> {
        self.dev.record("display:backlight", if on { "1" } else { "0" });
        Ok(())
    }
}

// ------------------------------------------------------------------ plumbing

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("ui bus connect: {e}")))
}

fn dev_fail(e: DisplayError) -> Fail {
    Fail::new(format!("display: {e}"))
}

fn field(client: &mut Client, key: StateKey, name: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(name).map(|v| v.to_string()))
}

fn push(client: &mut Client, key: StateKey, fields: &[(&str, &str)]) -> Result<(), Fail> {
    let v: Vec<(String, Val)> = fields
        .iter()
        .map(|(k, value)| (k.to_string(), Val::Text(value.to_string())))
        .collect();
    client
        .state_push(key, &v)
        .map_err(|e| Fail::new(format!("push {key:?}: {e}")))?;
    Ok(())
}

/// The hop-on commands the service pushed, read out of its own journal — the
/// same seam the vehicle scenarios use for `scooter:governor`
/// (`svc.journal_pos("queue:scooter:governor=ondemand")`). A `queue_receive`
/// cannot be used here: the broker treats `deadline 0` as "no deadline" (it
/// waits up to an hour) and there is no non-blocking receive in the contract.
fn queue_notes(svc: &Service) -> Vec<String> {
    let prefix = format!("queue:{Q_HOP_ON}=");
    svc.journal()
        .iter()
        .filter(|s| s.starts_with(&prefix))
        .cloned()
        .collect()
}

/// Advance the virtual clock `ms` and let the service fire every deadline.
fn drive(
    svc: &mut Service,
    bus: &mut Client,
    disp: &mut ScriptedDisplay<'_>,
    clock: &crate::Clock,
    ms: u64,
) -> Result<(), Fail> {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, disp).map_err(dev_fail)
}

fn actions(dev: &Devices, line: &str, value: &str) -> Vec<DeviceAction> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line && a.value == value)
        .collect()
}

fn count(dev: &Devices, line: &str, value: &str) -> usize {
    actions(dev, line, value).len()
}



// ------------------------------------------------------------------ scenarios

/// BOT-02 — the UI start writes `dashboard:ready=true`; the field is owned by
/// the UI and re-asserted whenever it goes missing (on startup and after any
/// bus reconnect). The consumer half — `vehicle-service` waiting on it
/// before `ready-to-drive` — is VS-02/BOT-03.
fn bot_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new();
    let mut disp = ScriptedDisplay { dev };

    steps.push("DBC start: the dashboard process comes up".into());
    svc.start(&mut bus, &mut disp, clock.now_ms()).map_err(dev_fail)?;

    let ready = field(client, StateKey::Dashboard, "ready")?;
    check!(
        ready.as_deref() == Some("true"),
        "dashboard.ready={ready:?}, want true (BOT-02)"
    );
    check!(
        svc.journal_pos("bus:dashboard.ready=true").is_some(),
        "the ready publish must be journalled"
    );
    trace.state_set("dashboard", "ready", "true");

    steps.push("the field is lost (a bus reconnect): the UI re-asserts it".into());
    push(client, StateKey::Dashboard, &[("ready", "")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    let ready = field(client, StateKey::Dashboard, "ready")?;
    check!(
        ready.as_deref() == Some("true"),
        "dashboard.ready={ready:?} after a lost field, want true"
    );
    Ok(())
}

/// BOT-04 — while the UI runs, a vehicle transition to `shutting-down` **or** a
/// SIGTERM blacks the display out (`forceBlackout`). The signal *delivery* is
/// the H3 row; the handler body is the shipped `Service::shutdown`.
fn bot_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new();
    let mut disp = ScriptedDisplay { dev };

    svc.start(&mut bus, &mut disp, clock.now_ms()).map_err(dev_fail)?;
    drive(&mut svc, &mut bus, &mut disp, &clock, 1)?;
    check!(
        svc.phase() == Phase::Running,
        "precondition: the UI is running, phase={:?}",
        svc.phase()
    );

    steps.push("vehicle state → shutting-down: the display blacks out".into());
    push(client, StateKey::Vehicle, &[("state", "shutting-down")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    check!(
        svc.screen() == Screen::Shutdown,
        "screen={:?}, want Shutdown",
        svc.screen()
    );
    check!(
        count(dev, "display:blackout", "1") == 1,
        "forceBlackout was not recorded on the vehicle-state path"
    );
    trace.state_set("display", "blackout", "1");

    steps.push("SIGTERM: the handler body blacks the display out too".into());
    // Same broker, a fresh UI process (in-process instance): the vehicle is no
    // longer shutting down, so only the signal path can black this one out.
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    let mut svc2 = Service::new();
    svc2.start(&mut bus, &mut disp, clock.now_ms()).map_err(dev_fail)?;
    drive(&mut svc2, &mut bus, &mut disp, &clock, 1)?;
    svc2.shutdown(&mut disp).map_err(dev_fail)?;
    check!(
        count(dev, "display:blackout", "1") == 2,
        "the SIGTERM handler did not black the display out"
    );
    check!(
        svc2.screen() == Screen::Shutdown,
        "screen={:?} after SIGTERM, want Shutdown",
        svc2.screen()
    );
    Ok(())
}

/// BOT-05 — the cluster is the first frame. `start` paints exactly one frame,
/// lands in `Running`/`Cluster`, and publishes `dashboard.ready`; no later pump
/// or time may produce a splash or a second frame. The **first-frame time** is
/// a hardware check; the ordering is what this scenario asserts.
fn bot_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new();
    let mut disp = ScriptedDisplay { dev };

    steps.push("start: the cluster is the first frame (no UI splash)".into());
    svc.start(&mut bus, &mut disp, clock.now_ms()).map_err(dev_fail)?;
    let frame_ms = clock.now_ms();
    check!(svc.phase() == Phase::Running, "phase={:?}", svc.phase());
    check!(svc.screen() == Screen::Cluster, "screen={:?}", svc.screen());
    check!(
        svc.journal_pos("boot:cluster-is-first-frame (no UI splash)")
            .is_some(),
        "the no-splash boot must be journalled"
    );
    // Exactly one display action at boot, and it is the first frame: a splash,
    // a held boot screen or a blackout would add a record here.
    let boot_actions = dev.recorded();
    check!(
        boot_actions.len() == 1
            && boot_actions[0].line == "display:frame"
            && boot_actions[0].value == "1",
        "boot must issue exactly one display action (the first frame), got {boot_actions:?}"
    );
    check!(
        count(dev, "display:frame", "1") == 1,
        "first_frame must be called exactly once at start"
    );
    check!(
        field(client, StateKey::Dashboard, "ready")?.as_deref() == Some("true"),
        "dashboard.ready must be true after the first frame (BOT-02)"
    );

    steps.push("later time must not paint another frame or a splash".into());
    drive(&mut svc, &mut bus, &mut disp, &clock, 3_000)?;
    let later_actions = dev.recorded();
    check!(
        later_actions.len() == 1
            && later_actions[0].line == "display:frame"
            && later_actions[0].value == "1",
        "a later pump/time painted a frame or a splash: {later_actions:?}"
    );
    check!(svc.phase() == Phase::Running, "phase={:?}", svc.phase());
    check!(svc.screen() == Screen::Cluster, "screen={:?}", svc.screen());

    // The instant is recorded against the virtual clock; the *figure* is the H3
    // row in HARDWARE-CHECKLIST.md (no board/GPU here).
    trace.push(TraceEvent::StateSet {
        key: "dashboard".to_string(),
        field: "first-frame-ms".to_string(),
        value: frame_ms.to_string(),
    });
    Ok(())
}

/// UI-01 — the hop-on combo: learn a sequence, commit it on input idle, lock,
/// refuse a wrong prefix, unlock on the stored sequence, and hold the lock-screen
/// backlight for the delay. The combo is a `scootui` setting (survives the one-settings-set model); the
/// command side is the `scooter:hop-on` queue `vehicle-service` drains.
fn ui_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new();
    let mut disp = ScriptedDisplay { dev };

    svc.start(&mut bus, &mut disp, clock.now_ms()).map_err(dev_fail)?;
    drive(&mut svc, &mut bus, &mut disp, &clock, 1)?;
    push(client, StateKey::Vehicle, &[("state", "parked")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;

    steps.push("menu → learn: the FSM is put into hop-on-learning and nothing else".into());
    check!(svc.open_menu(), "the menu must open from the parked cluster");
    check!(svc.screen() == Screen::Menu, "screen={:?}", svc.screen());
    svc.hop_on_learn(&mut bus, &mut disp).map_err(dev_fail)?;
    check!(
        svc.hop_on().mode() == HopOnMode::Learning,
        "mode={:?}, want Learning",
        svc.hop_on().mode()
    );
    check!(
        queue_notes(&svc) == vec![format!("queue:{Q_HOP_ON}=engage-learning")],
        "learning must ask the FSM for hop-on-learning: {:?}",
        queue_notes(&svc)
    );
    check!(svc.close_menu(), "the menu must close");
    check!(
        svc.screen() != Screen::Menu,
        "closing the menu must leave the menu screen (screen={:?})",
        svc.screen()
    );

    steps.push("the rider presses LB then RB; 5 s of idle commits the combo".into());
    push(client, StateKey::Vehicle, &[("brake:left", "on")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    push(client, StateKey::Vehicle, &[("brake:left", "off")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    push(client, StateKey::Vehicle, &[("brake:right", "on")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    check!(
        svc.hop_on().captured() == [Token::LeftBrake, Token::RightBrake],
        "captured={:?}",
        svc.hop_on().captured()
    );
    // Release the right brake: the vehicle service publishes edges, so the next
    // press must be a fresh `off → on` transition.
    push(client, StateKey::Vehicle, &[("brake:right", "off")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;

    drive(&mut svc, &mut bus, &mut disp, &clock, 5_000)?;
    check!(
        svc.hop_on().mode() == HopOnMode::Idle,
        "mode={:?} after the idle commit",
        svc.hop_on().mode()
    );
    check!(
        svc.hop_on().last_result() == HopOnResult::Saved,
        "result={:?}",
        svc.hop_on().last_result()
    );
    let stored = field(client, StateKey::Settings, HOP_ON_COMBO)?;
    check!(
        stored.as_deref() == Some("LB|RB"),
        "settings {HOP_ON_COMBO}={stored:?}, want LB|RB"
    );
    check!(
        queue_notes(&svc)
            == vec![
                format!("queue:{Q_HOP_ON}=engage-learning"),
                format!("queue:{Q_HOP_ON}=release"),
            ],
        "learning must release the FSM when it ends: {:?}",
        queue_notes(&svc)
    );
    trace.state_set("settings", HOP_ON_COMBO, "LB|RB");

    steps.push("activate: the lock engages and the lock screen comes up".into());
    svc.hop_on_activate(&mut bus, &mut disp).map_err(dev_fail)?;
    check!(
        svc.hop_on().mode() == HopOnMode::Locked,
        "mode={:?}, want Locked",
        svc.hop_on().mode()
    );
    check!(svc.screen() == Screen::Lock, "screen={:?}", svc.screen());
    check!(
        queue_notes(&svc).last().map(String::as_str) == Some("queue:scooter:hop-on=engage"),
        "activating must ask the FSM to engage: {:?}",
        queue_notes(&svc)
    );
    trace.state_set("display", "backlight", "1");

    steps.push("30 s of lock: the backlight goes off, the lock stays".into());
    drive(&mut svc, &mut bus, &mut disp, &clock, 30_000)?;
    check!(
        count(dev, "display:backlight", "0") == 1,
        "the lock-screen backlight was not turned off after the delay"
    );
    check!(
        svc.hop_on().mode() == HopOnMode::Locked,
        "the backlight delay must not unlock"
    );

    steps.push("a wrong leading press (HORN) never unlocks; idle clears the buffer".into());
    push(client, StateKey::Vehicle, &[("horn:button", "on")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    push(client, StateKey::Vehicle, &[("horn:button", "off")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    drive(&mut svc, &mut bus, &mut disp, &clock, 5_000)?;
    check!(
        svc.hop_on().mode() == HopOnMode::Locked,
        "a wrong prefix must not unlock (mode={:?})",
        svc.hop_on().mode()
    );
    check!(
        svc.hop_on().captured().is_empty(),
        "idle must clear the locked buffer"
    );
    check!(
        queue_notes(&svc).len() == 3,
        "a wrong prefix must not touch the FSM queue: {:?}",
        queue_notes(&svc)
    );

    steps.push("the stored sequence LB, RB unlocks".into());
    push(client, StateKey::Vehicle, &[("brake:left", "on")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    push(client, StateKey::Vehicle, &[("brake:left", "off")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    push(client, StateKey::Vehicle, &[("brake:right", "on")])?;
    svc.pump(&mut bus, &mut disp).map_err(dev_fail)?;
    check!(
        svc.hop_on().mode() == HopOnMode::Idle,
        "mode={:?}, want Idle after unlocking",
        svc.hop_on().mode()
    );
    check!(
        svc.hop_on().last_result() == HopOnResult::Unlocked,
        "result={:?}",
        svc.hop_on().last_result()
    );
    check!(svc.screen() == Screen::Cluster, "screen={:?}", svc.screen());
    check!(
        queue_notes(&svc).last().map(String::as_str) == Some("queue:scooter:hop-on=release"),
        "unlocking must release the FSM: {:?}",
        queue_notes(&svc)
    );
    check!(
        count(dev, "display:backlight", "1") == 2,
        "unlocking must restore the backlight"
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "BOT-02",
        title: "UI start writes dashboard:ready=true, and re-asserts it when it is lost",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bot_02,
    },
    Scenario {
        id: "BOT-04",
        title: "shutting-down / SIGTERM → display blackout (forceBlackout)",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: bot_04,
    },
    Scenario {
        id: "BOT-05",
        title: "cluster is the first frame, exactly once; no splash, no animation",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || "[scooter]\nonboarding-completed = true\n".to_string(),
        run: bot_05,
    },
    Scenario {
        id: "UI-01",
        title: "hop-on combo: learn, commit, lock, refuse a wrong prefix, unlock",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || "[scooter]\nonboarding-completed = true\n".to_string(),
        run: ui_01,
    },
];
