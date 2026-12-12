//! Harness self-tests — *the harness's own* behaviour, not a scooter behaviour.
//!
//! These are not catalogue ids (`corpus: false`). Two exist and both earn their
//! place: one proves the `Devices` facade and the virtual clock are deterministic
//! with no wall-clock sleep, and one is the **deliberately-failing scenario** the
//! the acceptance run asks for, to show the runner reports a violated expectation
//! instead of passing or panicking.

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

/// Harness self-test: the scripted device stub plus the virtual clock, end to
/// end through the runner: injected inputs are readable, hardware actions are
/// recorded at *virtual* timestamps, expectations are satisfied, and no wall
/// time was spent.
fn devices_and_clock(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("inject the physical precondition (kickstand up, brake held)");
    ctx.devices.inject("gpio:kickstand", "up");
    ctx.devices.inject("gpio:brake-left", "held");
    check!(
        ctx.devices.input("gpio:kickstand").as_deref() == Some("up"),
        "injected input not readable from the stub"
    );

    ctx.step("declare the hardware actions the service must perform");
    ctx.devices.expect("gpio:engine_power", "on");
    ctx.devices.expect("gpio:handlebar_lock", "pulse");

    ctx.step("advance the virtual clock by 1500 ms — instantly, no sleep");
    ctx.clock.advance(1500);
    check!(
        ctx.clock.now_ms() == 1500,
        "virtual clock did not advance exactly"
    );

    ctx.step("the service drives the hardware (recorded at the virtual timestamp)");
    let at = ctx.devices.record("gpio:engine_power", "on");
    check!(
        at == 1500,
        "hardware action stamped {at}ms, expected the virtual 1500ms"
    );

    ctx.clock.advance(200);
    ctx.devices.record("gpio:handlebar_lock", "pulse");
    check!(ctx.clock.now_ms() == 1700, "virtual clock drifted");
    check!(
        ctx.devices.last("gpio:handlebar_lock").map(|a| a.at_ms) == Some(1700),
        "second action not stamped from virtual time"
    );

    ctx.step("expectations are checked by the runner after the body returns");
    Ok(())
}

/// Deliberately-failing self-test: drives the real broker through a genuine
/// stimulus and then asserts an impossible outcome, so the runner's failure
/// path (and the run record) can be inspected. Never part of the pass set.
fn deliberately_fails(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("real stimulus: write scooter.auto-standby-seconds = 450");
    let changed = ctx.write_setting("scooter.auto-standby-seconds", "450")?;
    check!(!changed.is_empty(), "the stimulus did not reach the broker");

    ctx.step("assert an impossible value — this MUST fail");
    let got = ctx.setting("scooter.auto-standby-seconds")?;
    check!(
        got.as_deref() == Some("999"),
        "DELIBERATE FAILURE (harness demonstration): expected an impossible value 999, \
         the real state holds {got:?}"
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "selftest-devices-clock",
        title: "Devices scripted stub + virtual clock are deterministic (no wall-clock sleep)",
        layer: Layer::H1,
        hw: Hw::N,
        corpus: false,
        settings_toml: || String::new(),
        run: devices_and_clock,
    },
    Scenario {
        id: "selftest-deliberate-fail",
        title: "deliberately-failing scenario: a violated expectation is reported, not passed",
        layer: Layer::H1,
        hw: Hw::N,
        corpus: false,
        settings_toml: || String::new(),
        run: deliberately_fails,
    },
];
