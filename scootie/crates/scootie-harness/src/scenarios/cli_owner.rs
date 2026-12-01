//! CLI-01 — `scootie-cli unlock` reaches the unlocked state.
//!
//! The shipped CLI is driven **in-process** against the scenario's real broker:
//! its `unlock` is a plain untagged `queue_send("scooter:state", "unlock")`,
//! which the vehicle consumer resolves to `Principal::local` and authorizes as
//! owner authority. No BLE session is involved anywhere on this path.

use scootie_bus::state_keys_capnp::StateKey;
use scootie_vehicle::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

use super::vehicle::{connect, defaults, ScriptedHw};

fn veh_state(client: &mut scootie_bus::client::Client) -> Result<String, Fail> {
    Ok(client
        .state_get(StateKey::Vehicle)
        .map_err(|e| Fail::new(format!("state_get(vehicle): {e}")))?
        .get("state")
        .map(|v| v.to_string())
        .unwrap_or_default())
}

pub(crate) fn cli_01(ctx: &mut Ctx) -> Result<(), Fail> {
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

    steps.push("scootie-cli unlock against the live broker".into());
    let code = scootie_cli::applet_main(vec![
        "scootie-cli".to_string(),
        "--socket".to_string(),
        socket.display().to_string(),
        "unlock".to_string(),
    ]);
    check!(code == 0, "scootie-cli unlock exited {code}, want 0");

    steps.push("the vehicle consumer drains the untagged command as a local principal".into());
    svc.drain_commands(&mut bus, &mut hw);

    let state = veh_state(client)?;
    check!(state == "parked", "after unlock state={state:?}, want parked");
    check!(
        svc.journal_pos("command refused").is_none(),
        "a local CLI unlock must never be refused"
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "CLI-01",
    title: "scootie-cli unlock (local principal) -> parked",
    layer: Layer::H2,
    hw: Hw::P,
    corpus: true,
    settings_toml: || String::new(),
    run: cli_01,
}];
