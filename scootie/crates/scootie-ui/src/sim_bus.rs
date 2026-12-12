//! The desktop simulator's **bus I/O**, shared by the `scootie-sim` CLI and
//! its Slint control panel.
//!
//! The *state logic* lives in [`crate::sim`] (pure, unit-tested); this module is
//! the thin I/O around it — apply a list of [`Op`]s to a broker, own the
//! auto-drive timer, and parse the one command grammar both front-ends speak.
//! The panel builds a command string per button and runs it through the same
//! [`parse`]/[`apply`] the CLI uses, so "what the panel can do" and "what the
//! CLI can do" cannot drift.
//!
//! Host-only: `lib.rs` compiles it behind the `desktop` feature, so the linuxkms
//! device build (which selects `linuxkms`, not `desktop`) never carries it —
//! the same gating the two dev-only bins use.

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::sim::{AutoDrive, Sim, SimRoute};
use crate::viewmodel::field_int;

/// Advance the 5 km/h/s speed ramp and route position four times per second.
pub const TICK_MS: u64 = 250;

/// The state keys `dump` can read back, by the panel's own channel names.
pub fn key_by_name(name: &str) -> Option<StateKey> {
    use scootie_bus::state_keys_capnp::StateKey as K;
    Some(match name {
        "vehicle" => K::Vehicle,
        "settings" => K::Settings,
        "engine-ecu" => K::EngineEcu,
        "dashboard" => K::Dashboard,
        "battery:0" => K::Battery0,
        "battery:1" => K::Battery1,
        "aux-battery" => K::AuxBattery,
        "cb-battery" => K::CbBattery,
        "scooter" => K::Scooter,
        "navigation" => K::Navigation,
        "gps" => K::Gps,
        "trip" => K::Trip,
        _ => return None,
    })
}

/// Apply one list of operations to the broker, in order.
pub fn apply(bus: &mut Client, ops: &[crate::sim::Op]) -> Result<(), String> {
    use crate::sim::Op;
    for op in ops {
        match op {
            Op::Push(key, fields) => {
                bus.state_push(*key, fields)?;
            }
            Op::SetAdd(set, member) => {
                bus.set_add(set, member)?;
                eprintln!("scootie-sim: fault+ {set} {member}");
            }
            Op::SetRemove(set, member) => {
                bus.set_remove(set, member)?;
            }
            Op::SetClear(set) => {
                for member in bus.set_all(set)? {
                    bus.set_remove(set, &member)?;
                    eprintln!("scootie-sim: fault- {set} {member}");
                }
            }
            Op::Queue(q, payload) => {
                bus.queue_send(q, payload)?;
                eprintln!(
                    "scootie-sim: queue {q} {}",
                    String::from_utf8_lossy(payload)
                );
            }
            Op::Topic(t, payload) => {
                bus.topic_publish(t, payload, 32)?;
                eprintln!(
                    "scootie-sim: topic {t} {}",
                    String::from_utf8_lossy(payload)
                );
            }
        }
    }
    Ok(())
}

/// One parsed command line (the CLI's REPL lines, and each panel button's
/// command string).
pub enum Command {
    /// Bus mutations to apply now (a preset may also carry an auto-drive target).
    Ops(Sim),
    /// Start (`Some`) or stop (`None`) the auto-drive loop.
    Autodrive(Option<f64>),
    Route(bool),
    Pause,
    Resume,
    Reset,
    Help,
    /// Read one key back and print it (a dev's "what does the bus hold now").
    Dump(String),
    Message(String),
    Quit,
}

/// Parse one command line. The grammar is the CLI's (`help` lists it); the panel
/// composes the same strings from its controls.
pub fn parse(line: &str) -> Result<Command, String> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let Some((&cmd, rest)) = toks.split_first() else {
        return Ok(Command::Message(String::new()));
    };
    let arg = |n: usize, what: &str| -> Result<&str, String> {
        rest.get(n)
            .copied()
            .ok_or_else(|| format!("{cmd}: missing {what}"))
    };
    let int = |n: usize, what: &str| -> Result<i64, String> {
        arg(n, what)?
            .parse::<i64>()
            .map_err(|_| format!("{cmd}: {what} must be an integer"))
    };
    let bounded = |n: usize, what: &str, min: i64, max: i64| -> Result<i64, String> {
        let value = int(n, what)?;
        if !(min..=max).contains(&value) {
            return Err(format!("{cmd}: {what} must be between {min} and {max}"));
        }
        Ok(value)
    };
    let number = |n: usize, what: &str| -> Result<f64, String> {
        let value: f64 = arg(n, what)?
            .parse()
            .map_err(|_| format!("{cmd}: {what} must be a number"))?;
        if !value.is_finite() {
            return Err(format!("{cmd}: {what} must be finite"));
        }
        Ok(value)
    };
    let choice = |n: usize, what: &str, values: &[&str]| -> Result<String, String> {
        let value = arg(n, what)?;
        if !values.contains(&value) {
            return Err(format!("{cmd}: expected {what}"));
        }
        Ok(value.to_string())
    };
    let sim = Sim::new();
    let c = match cmd {
        "preset" => {
            let name = arg(0, "a preset name")?;
            if ![
                "parked",
                "ready",
                "driving",
                "driving-fast",
                "low-battery",
                "single-battery",
                "charging",
                "navigation",
                "off",
            ]
            .contains(&name)
            {
                return Err(format!("unknown preset {name:?}"));
            }
            Command::Ops(sim.preset(name))
        }
        "speed" => Command::Ops(sim.speed(bounded(0, "km/h", 0, 100)?)),
        "power" => Command::Ops(
            sim.power(
                int(0, "watts")?
                    .checked_mul(1000)
                    .ok_or("power out of range")?,
            ),
        ),
        "total" => {
            let km = number(0, "km")?;
            if km < 0.0 || km > i64::MAX as f64 / 1000.0 {
                return Err("total: km out of range".into());
            }
            // `engine-ecu.odometer` is metres; the cluster prints floor(m/100)/10 km.
            Command::Ops(sim.odometer_m((km * 1000.0).round() as i64))
        }
        "battery" => Command::Ops(sim.battery(
            bounded(0, "slot", 0, 1)? as u8,
            bounded(1, "percent", 0, 100)?,
        )),
        "battery-present" => Command::Ops(sim.battery_present(
            bounded(0, "slot", 0, 1)? as u8,
            bounded(1, "0|1", 0, 1)? != 0,
        )),
        "cbb" => Command::Ops(sim.cb_battery(bounded(0, "percent", 0, 100)?)),
        "aux-voltage" => Command::Ops(sim.field(
            StateKey::AuxBattery,
            "voltage",
            scootie_bus::broker::Val::Int(bounded(0, "millivolts", 0, 20000)?),
        )),
        "aux" => Command::Ops(sim.aux_battery(bounded(0, "percent", 0, 100)?)),
        "state" => Command::Ops(sim.vehicle_state(&choice(
            0,
            "a vehicle state",
            crate::sim::VEHICLE_STATES,
        )?)),
        "blinker" => Command::Ops(sim.blinker(&choice(
            0,
            "off|left|right|both",
            &["off", "left", "right", "both"],
        )?)),
        "kickstand" => Command::Ops(sim.kickstand(&choice(0, "down|up", &["down", "up"])?)),
        "main-power" => Command::Ops(sim.main_power(choice(0, "on|off", &["on", "off"])? == "on")),
        "seatbox" => Command::Ops(sim.seatbox(&choice(0, "open|closed", &["open", "closed"])?)),
        "press" => Command::Ops(sim.button(arg(0, "an input")?, true)),
        "release" => Command::Ops(sim.button(arg(0, "an input")?, false)),
        // A whole tap / double-tap as `scootie-vehicle` emits it: the hash level
        // *and* the `buttons` edge, back to back (sub-second by construction).
        "tap" => {
            let n = arg(0, "an input")?;
            Command::Ops(sim.button(n, true).button(n, false))
        }
        "double-tap" => {
            let n = arg(0, "an input")?;
            Command::Ops(
                sim.button(n, true)
                    .button(n, false)
                    .button(n, true)
                    .button(n, false),
            )
        }
        "temp" => {
            let c = number(0, "°C")?;
            Command::Ops(sim.ambient(c))
        }
        "temp-clear" => Command::Ops(sim.ambient_clear()),
        "roadmode" => Command::Ops(sim.setting(
            "dashboard.road-display",
            &choice(
                0,
                "street|limit|overspeed|none",
                &["street", "limit", "overspeed", "none"],
            )?,
        )),
        "gps" => {
            let lat = number(0, "latitude")?;
            let lon = number(1, "longitude")?;
            let eph = if rest.len() > 2 {
                number(2, "accuracy")?
            } else {
                5.0
            };
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) || eph < 0.0 {
                return Err("gps: coordinates or accuracy out of range".into());
            }
            Command::Ops(sim.gps(lat, lon, eph))
        }
        "gps-clear" => Command::Ops(sim.gps_clear()),
        "road" => {
            arg(0, "a road name")?;
            Command::Ops(sim.road(&rest.join(" ")))
        }
        "limit" => {
            let v = arg(0, "a limit (or '-' to clear)")?;
            Command::Ops(sim.speed_limit(if v == "-" { "" } else { v }))
        }
        "trip" => {
            let avg = number(2, "average km/h")?;
            Command::Ops(sim.trip(int(0, "distance m")?, int(1, "duration s")?, avg))
        }
        "fault" => Command::Ops(sim.fault(arg(0, "a source")?, int(1, "code")?)),
        "unfault" => Command::Ops(sim.fault_clear(arg(0, "a source")?, int(1, "code")?)),
        "faults-clear" => Command::Ops(sim.faults_clear()),
        "theme" => Command::Ops(sim.theme(arg(0, "dark|light|auto")?)),
        "map" => Command::Ops(sim.map_view(arg(0, "2d|3d")?)),
        "combo" => Command::Ops(sim.hop_on_combo(arg(0, "a pipe-delimited combo")?)),
        "hop-on" => Command::Ops(sim.hop_on(arg(0, "engage|release")?)),
        "route" => Command::Route(match arg(0, "berlin|off")? {
            "berlin" => true,
            "off" => false,
            _ => return Err("route must be berlin or off".into()),
        }),
        "pause" => Command::Pause,
        "resume" => Command::Resume,
        "reset" => Command::Reset,
        "autodrive" => {
            let target = number(0, "km/h")?;
            if !(0.0..=100.0).contains(&target) {
                return Err("auto-drive speed must be between 0 and 100 km/h".into());
            }
            Command::Autodrive(Some(target))
        }
        "stop" => Command::Autodrive(None),
        "screen" => {
            let s = arg(0, "a screen")?;
            match s {
                "shutdown" => Command::Ops(sim.vehicle_state("shutting-down")),
                "map" | "cluster" => {
                    Command::Ops(sim.topic("simulator:view", s.as_bytes().to_vec()))
                }
                _ => return Err("screen: expected map, cluster, or shutdown".into()),
            }
        }
        "notify" => Command::Message(format!(
            "notify {}: the dock's producer is the <source>:fault set — use \
             `fault engine-ecu <code>` (the ECU service's `fault_raise`)",
            rest.first().copied().unwrap_or("")
        )),
        "help" => Command::Help,
        "dump" => Command::Dump(arg(0, "a state key")?.to_string()),
        "quit" | "exit" => Command::Quit,
        other => return Err(format!("unknown command {other:?} (try `help`)")),
    };
    Ok(c)
}

/// Commands for the single auto-drive worker. Pausing retains the route cursor.
pub enum DriveCommand {
    Target(f64),
    Pause,
    Resume,
    Reset,
    Stop,
}

pub struct DriveWorker {
    pub tx: Sender<DriveCommand>,
    pub handle: JoinHandle<()>,
    pub running: Arc<AtomicBool>,
}

/// Start the auto-drive worker with its own bus connection.
pub fn spawn_drive(socket: PathBuf, target: f64, route: bool) -> Result<DriveWorker, String> {
    let (tx, rx) = mpsc::channel::<DriveCommand>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let running = Arc::new(AtomicBool::new(true));
    let active = running.clone();
    let handle = std::thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            let mut bus = Client::connect(&socket).map_err(|e| e.to_string())?;
            let odometer = field_int(&bus.state_get(StateKey::EngineEcu)?, "odometer").unwrap_or(0);
            let a = field_int(&bus.state_get(StateKey::Battery0)?, "charge").unwrap_or(80) as f64;
            let b = field_int(&bus.state_get(StateKey::Battery1)?, "charge").unwrap_or(80) as f64;
            let mut drive = AutoDrive::start(target, odometer, [a, b]);
            if route {
                apply(&mut bus, &drive.set_route(Some(SimRoute::berlin())))?;
            }
            drive.resume();
            let _ = ready_tx.send(Ok(()));
            let mut next_tick = Instant::now() + Duration::from_millis(TICK_MS);
            loop {
                let ops = match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now()))
                {
                    Ok(DriveCommand::Target(t)) => {
                        drive.set_target(t);
                        Vec::new()
                    }
                    Ok(DriveCommand::Pause) => drive.pause(),
                    Ok(DriveCommand::Resume) => {
                        drive.resume();
                        Vec::new()
                    }
                    Ok(DriveCommand::Reset) => drive.reset_route(),
                    Ok(DriveCommand::Stop) => {
                        apply(&mut bus, &drive.pause())?;
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => Vec::new(),
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                apply(&mut bus, &ops)?;
                if Instant::now() >= next_tick {
                    apply(&mut bus, &drive.tick(TICK_MS))?;
                    next_tick = Instant::now() + Duration::from_millis(TICK_MS);
                }
                active.store(!drive.paused() && !drive.finished(), Ordering::Relaxed);
            }
            Ok(())
        })();
        active.store(false, Ordering::Relaxed);
        if let Err(e) = result {
            let _ = ready_tx.send(Err(e.clone()));
            eprintln!("scootie-sim: auto-drive: {e}");
        }
    });
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(DriveWorker {
            tx,
            handle,
            running,
        }),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            let _ = handle.join();
            Err("auto-drive thread exited".into())
        }
    }
}

/// Print the shared control list (`help`).
pub fn print_controls() {
    println!("scootie-sim controls (each writes real bus state; see src/sim.rs):");
    for (cmd, what) in crate::sim::CONTROLS {
        println!("  {cmd:<34} {what}");
    }
    println!("\nmodes:  REPL (stdin) | -c COMMAND (repeatable) | --script FILE");
}

#[cfg(test)]
#[path = "../tests/unit/sim_bus.rs"]
mod tests;
