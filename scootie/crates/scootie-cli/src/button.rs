//! Bench input injection using the same state and raw edges as the vehicle.

use std::{thread, time::Duration};

use scootie_bus::{
    broker::Val,
    client::{Client, Op},
    state_keys_capnp::StateKey,
};

use crate::style::Style;
use crate::CliError;

pub const HELP: &str = "button <press|release|tap|double-tap> <brakeleft|brakeright|brakes>\n\
Also accepts joined commands, e.g. button tap-brakeleft.\n\
Inject dashboard input state and button edges for bench testing.\n\
brakes means both levers. Tap holds for 100 ms; double-tap adds a 100 ms gap.\n\
For a longer hold, use press, wait, then release.\n\
These simulate bus inputs, not hardware GPIOs; use with dbc-standalone.sh.\n\
Examples:\n\
  scootie-cli button double-tap-brakeleft\n\
  scootie-cli button press brakes\n\
  scootie-cli button release brakes";

pub fn run(client: &mut Client, args: &[String], style: Style) -> Result<String, CliError> {
    let (action, button) = match args {
        [joined] => joined
            .rsplit_once('-')
            .ok_or_else(|| CliError::Usage(HELP.into()))?,
        [action, button] => (action.as_str(), button.as_str()),
        _ => return Err(CliError::Usage(HELP.into())),
    };
    if !matches!(action, "press" | "release" | "tap" | "double-tap") {
        return Err(CliError::Usage(format!(
            "unknown button action: {action}\n{HELP}"
        )));
    }
    let fields: &[&str] = match button {
        "brakeleft" => &["brake:left"],
        "brakeright" => &["brake:right"],
        "brakes" => &["brake:left", "brake:right"],
        _ => {
            return Err(CliError::Usage(format!("unknown button: {button}\n{HELP}")));
        }
    };
    match action {
        "press" => edge(client, fields, true)?,
        "release" => edge(client, fields, false)?,
        _ => {
            tap(client, fields)?;
            if action == "double-tap" {
                thread::sleep(Duration::from_millis(100));
                tap(client, fields)?;
            }
        }
    }
    Ok(format!("{}: {}", style.bold(button), style.green(action)))
}

fn tap(client: &mut Client, fields: &[&str]) -> Result<(), CliError> {
    let press = edge(client, fields, true);
    if press.is_ok() {
        thread::sleep(Duration::from_millis(100));
    }
    // An acknowledgement can be lost after the press was applied. Attempt the
    // release even in that case, while retaining the initial error for callers.
    let release = edge(client, fields, false);
    press?;
    release
}

fn edge(client: &mut Client, fields: &[&str], pressed: bool) -> Result<(), CliError> {
    let level = if pressed { "on" } else { "off" };
    let mut ops = vec![Op::Push(
        StateKey::Vehicle,
        fields
            .iter()
            .map(|field| ((*field).into(), Val::Text(level.into())))
            .collect(),
    )];
    for field in fields {
        ops.push(Op::TopicPublish(
            "buttons".into(),
            format!("{field}:{level}").into_bytes(),
            32,
        ));
    }
    // The UI reads held levels as well as edges. Commit both together, including
    // simultaneous lever presses, so subscribers cannot see a partial update.
    client.transaction(&ops)?;
    Ok(())
}
