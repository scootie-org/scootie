//! `cli-owner-unlock` — `scootie-cli unlock` reaches the unlocked state.
//!
//! The shipped CLI is driven **in-process** against the scenario's real broker:
//! its `unlock` is a plain untagged `queue_send("scooter:state", "unlock")`,
//! which the vehicle consumer resolves to `Principal::local` and authorizes as
//! owner authority. No BLE session is involved anywhere on this path.

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_vehicle::consts::{
    IN_BRAKE_LEFT, IN_BRAKE_RIGHT, IN_HANDLEBAR_LOCK_SENSOR, IN_KICKSTAND, IN_SEATBOX_LOCK_SENSOR,
};
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

struct ScriptedHw<'a> {
    dev: &'a Devices,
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

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn defaults(dev: &Devices) {
    for (line, on) in [
        (IN_KICKSTAND, true),
        (IN_BRAKE_LEFT, false),
        (IN_BRAKE_RIGHT, false),
        (IN_SEATBOX_LOCK_SENSOR, true),
        (IN_HANDLEBAR_LOCK_SENSOR, true),
    ] {
        dev.inject(&format!("in:{line}"), if on { "1" } else { "0" });
    }
}

fn veh_state(client: &mut Client) -> Result<String, Fail> {
    Ok(client
        .state_get(StateKey::Vehicle)
        .map_err(|e| Fail::new(format!("state_get(vehicle): {e}")))?
        .get("state")
        .map(|v| v.to_string())
        .unwrap_or_default())
}

pub(crate) fn cli_owner_unlock(ctx: &mut Ctx) -> Result<(), Fail> {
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
    check!(
        state == "parked",
        "after unlock state={state:?}, want parked"
    );
    check!(
        svc.journal_pos("command refused").is_none(),
        "a local CLI unlock must never be refused"
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "cli-owner-unlock",
    title: "scootie-cli unlock (local principal) -> parked",
    layer: Layer::H2,
    hw: Hw::P,
    corpus: true,
    settings_toml: || String::new(),
    run: cli_owner_unlock,
}];
