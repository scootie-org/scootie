//! Small operational commands over the existing owner-controlled bus API.
use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::table;

fn value(h: &Hash, name: &str) -> String {
    match h.get(name) {
        Some(Val::Text(v)) if !v.is_empty() => v.clone(),
        Some(Val::Int(v)) => v.to_string(),
        Some(Val::Float(v)) => v.to_string(),
        Some(Val::Bool(v)) => v.to_string(),
        _ => "unknown".into(),
    }
}
fn scaled(h: &Hash, name: &str, divisor: f64, unit: &str) -> String {
    match value(h, name).parse::<f64>() {
        Ok(n) if n.is_finite() => format!("{:.2} {unit}", n / divisor),
        _ => "unknown".into(),
    }
}
fn get(c: &mut Client, key: StateKey) -> Result<Hash, String> {
    c.state_get(key)
        .map_err(|e| format!("{}: {e}", scootie_bus::state_key_wire(key)))
}
fn status_only(args: &[String]) -> Result<(), String> {
    if args.is_empty() || args == ["status"] {
        Ok(())
    } else {
        Err("expected no argument or 'status'".into())
    }
}

pub fn batteries(c: &mut Client, args: &[String]) -> Result<String, String> {
    let args = if args.first().map(String::as_str) == Some("status") {
        &args[1..]
    } else {
        args
    };
    let ids: Vec<&str> = if args.is_empty() {
        vec!["0", "1", "aux", "cb"]
    } else {
        args.iter().map(String::as_str).collect()
    };
    if ids
        .iter()
        .any(|id| !matches!(*id, "0" | "1" | "aux" | "cb"))
    {
        return Err("battery IDs: 0, 1, aux, cb".into());
    }
    let mut sections = Vec::new();
    for id in ids {
        let key = match id {
            "0" => StateKey::Battery0,
            "1" => StateKey::Battery1,
            "aux" => StateKey::AuxBattery,
            _ => StateKey::CbBattery,
        };
        let h = get(c, key)?;
        let mut rows: Vec<(&str, String)> = Vec::new();
        if h.is_empty() {
            rows.push(("status", "unknown (no published data)".into()));
        } else {
            if id != "aux" {
                rows.push(("present", value(&h, "present")));
            }
            if value(&h, "present") != "false" {
                rows.push((
                    "state",
                    value(
                        &h,
                        if matches!(id, "aux" | "cb") {
                            "charge-status"
                        } else {
                            "state"
                        },
                    ),
                ));
                rows.push(("charge", format!("{} %", value(&h, "charge"))));
                rows.push((
                    "voltage",
                    scaled(
                        &h,
                        if id == "cb" {
                            "cell-voltage"
                        } else {
                            "voltage"
                        },
                        if id == "cb" { 1_000_000.0 } else { 1000.0 },
                        "V",
                    ),
                ));
                if id != "aux" {
                    rows.push((
                        "current",
                        scaled(
                            &h,
                            "current",
                            if id == "cb" { 1_000_000.0 } else { 1000.0 },
                            "A",
                        ),
                    ));
                    rows.push(("health", format!("{} %", value(&h, "state-of-health"))));
                    rows.push(("cycles", value(&h, "cycle-count")));
                    if id == "cb" {
                        rows.push(("temperature", format!("{} C", value(&h, "temperature"))));
                        rows.push((
                            "capacity",
                            format!(
                                "{} / {}",
                                scaled(&h, "remaining-capacity", 1_000_000.0, "Ah"),
                                scaled(&h, "full-capacity", 1_000_000.0, "Ah")
                            ),
                        ));
                    } else {
                        rows.push((
                            "capacity",
                            format!(
                                "{} / {}",
                                scaled(&h, "remaining-capacity", 1000.0, "Ah"),
                                scaled(&h, "full-capacity", 1000.0, "Ah")
                            ),
                        ));
                        rows.push((
                            "temperature",
                            format!(
                                "{} [{}, {}, {}, {}] C",
                                value(&h, "temperature-state"),
                                value(&h, "temperature:0"),
                                value(&h, "temperature:1"),
                                value(&h, "temperature:2"),
                                value(&h, "temperature:3")
                            ),
                        ));
                        rows.push(("serial", value(&h, "serial-number")));
                        rows.push(("firmware", value(&h, "fw-version")));
                    }
                }
            }
        }
        if matches!(id, "0" | "1") {
            // Presence is not proof that an energized pack was powered off.
            // Keep fault and shutdown evidence visible even after removal.
            let faults = c.set_all(&format!("battery:{id}:fault"))?;
            rows.push(("power-confirmed-off", value(&h, "power-confirmed-off")));
            rows.push((
                "faults",
                if faults.is_empty() {
                    "none reported".into()
                } else {
                    faults.join(", ")
                },
            ));
        }
        sections.push(table::section(&format!("Battery {id}"), "", &rows));
    }
    Ok(sections.join("\n\n"))
}

pub fn version(c: &mut Client, args: &[String]) -> Result<String, String> {
    status_only(args)?;
    let mut out = Vec::new();
    for (label, key) in [("MDB", StateKey::VersionMdb), ("DBC", StateKey::VersionDbc)] {
        let h = get(c, key)?;
        let version = if value(&h, "version") != "unknown" {
            value(&h, "version")
        } else {
            value(&h, "version_id")
        };
        let mut rows: Vec<(&str, String)> = Vec::new();
        for field in ["kernel_release", "kernel_check", "kernel_check_detail"] {
            if h.contains_key(field) {
                rows.push((field, value(&h, field)));
            }
        }
        out.push(table::section(label, &version, &rows));
    }
    out.push(table::section(
        "nRF",
        &value(&get(c, StateKey::System)?, "nrf-fw-version"),
        &[],
    ));
    out.push(table::section(
        "ECU",
        &value(&get(c, StateKey::EngineEcu)?, "fw-version"),
        &[],
    ));
    for (id, key) in [(0, StateKey::Battery0), (1, StateKey::Battery1)] {
        let h = get(c, key)?;
        out.push(table::section(
            &format!("Battery {id}"),
            &if value(&h, "present") == "false" {
                "not present".into()
            } else {
                value(&h, "fw-version")
            },
            &[],
        ));
    }
    let ota = get(c, StateKey::Ota)?;
    for component in ["mdb", "dbc"] {
        let mut rows: Vec<(&str, String)> = Vec::new();
        for field in ["update-version", "error", "error-message"] {
            let key = format!("{field}:{component}");
            if matches!(ota.get(&key), Some(Val::Text(v)) if !v.is_empty()) {
                rows.push((field, value(&ota, &key)));
            }
        }
        out.push(table::section(
            &format!("OTA {component}"),
            &format!("status={}", value(&ota, &format!("status:{component}"))),
            &rows,
        ));
    }
    Ok(out.join("\n"))
}

pub fn vehicle(c: &mut Client, args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        Some("lock" | "unlock" | "open") if args.len() == 1 => command(c, &args[0]),
        _ => {
            status_only(args)?;
            let h = get(c, StateKey::Vehicle)?;
            let rows: Vec<(&str, String)> = [
                "state",
                "kickstand",
                "handlebar:lock-sensor",
                "handlebar:position",
                "seatbox:lock",
                "brake:left",
                "brake:right",
            ]
            .iter()
            .map(|k| (*k, value(&h, k)))
            .collect();
            Ok(table::render(0, &rows))
        }
    }
}
pub fn modem(c: &mut Client, args: &[String]) -> Result<String, String> {
    match args {
        [verb] if matches!(verb.as_str(), "enable" | "disable") => {
            c.queue_send("scooter:modem", verb.as_bytes())?;
            return Ok(format!(
                "modem {verb} request queued; completion is not confirmed. Check 'modem status'."
            ));
        }
        [apn] if apn == "apn" => return apn_status(c),
        [apn, get] if apn == "apn" && get == "get" => return apn_status(c),
        [apn, set, value] if apn == "apn" && set == "set" => {
            c.state_push(
                StateKey::Settings,
                &[("cellular.apn".into(), Val::Text(value.clone()))],
            )?;
            return Ok("APN setting saved; modem application is asynchronous. Check 'modem apn get' and 'modem status'.".into());
        }
        _ => status_only(args)?,
    }
    let modem = get(c, StateKey::Modem)?;
    let internet = get(c, StateKey::Internet)?;
    let quality = match value(&internet, "signal-quality").parse::<u8>() {
        Ok(percent @ 0..=100) => format!("{percent}%"),
        _ => "unknown".into(),
    };
    let healthy_context = value(&modem, "power-state") == "on"
        && matches!(value(&modem, "sim-state").as_str(), "present" | "ready")
        && matches!(value(&modem, "registration").as_str(), "home" | "roaming");
    let optional_state = |field| match modem.get(field) {
        Some(Val::Text(v)) if v.is_empty() && healthy_context => "none".to_string(),
        _ => value(&modem, field),
    };
    let apn = match modem.get("apn") {
        Some(Val::Text(v)) if !v.is_empty() => v.clone(),
        Some(Val::Text(_)) if value(&modem, "apn-known") == "true" => "operator default".into(),
        _ => "unknown".into(),
    };
    // The debounced dashboard connectivity flag intentionally lags outages.
    // Diagnostics show the current bearer and internet probe separately.
    let rows: Vec<(&str, String)> = vec![
        ("power-state", value(&modem, "power-state")),
        ("SIM status", value(&modem, "sim-state")),
        ("SIM lock", optional_state("sim-lock")),
        ("registration", value(&modem, "registration")),
        ("connection status", value(&internet, "modem-state")),
        ("internet status", value(&internet, "status")),
        ("APN (modem profile)", apn),
        ("access-tech", value(&internet, "access-tech")),
        ("link quality", quality),
        ("ip-address", value(&internet, "ip-address")),
        ("error-state", optional_state("error-state")),
    ];
    Ok(table::render(0, &rows))
}
pub fn command(c: &mut Client, command: &str) -> Result<String, String> {
    let queue = if command == "open" {
        "scooter:seatbox"
    } else {
        "scooter:state"
    };
    // Deliberately no policy check here: an untagged local send is the whole
    // point. The guarantee that this acts with owner authority is enforced at
    // the consumer, `scootie-vehicle/src/service.rs::command`, which resolves
    // `Origin::Local` to `Principal::local` and authorizes every verb.
    c.queue_send(queue, command.as_bytes())?;
    Ok(format!(
        "{command} request queued; completion is not confirmed. Check 'vehicle status'."
    ))
}

fn apn_status(c: &mut Client) -> Result<String, String> {
    let settings = get(c, StateKey::Settings)?;
    let modem = get(c, StateKey::Modem)?;
    let configured = match settings.get("cellular.apn") {
        Some(Val::Text(v)) if v.is_empty() => "(empty)".into(),
        _ => value(&settings, "cellular.apn"),
    };
    let applied = match modem.get("apn") {
        Some(Val::Text(v)) if !v.is_empty() => v.clone(),
        Some(Val::Text(_)) if value(&modem, "apn-known") == "true" => "operator default".into(),
        _ => "unknown".into(),
    };
    Ok(table::render(
        0,
        &[
            ("configured APN", configured),
            ("modem profile APN", applied),
        ],
    ))
}

pub fn settings(c: &mut Client, args: &[String]) -> Result<String, String> {
    match args {
        [] => get(c, StateKey::Settings).map(|h| crate::fmt_hash(&h)),
        [verb] if matches!(verb.as_str(), "list" | "get") => {
            get(c, StateKey::Settings).map(|h| crate::fmt_hash(&h))
        }
        [verb, keys @ ..] if verb == "get" => {
            let h = get(c, StateKey::Settings)?;
            let mut out = Vec::new();
            for key in keys {
                let v = h
                    .get(key)
                    .ok_or_else(|| format!("setting not found: {key}"))?;
                out.push(if keys.len() == 1 {
                    crate::fmt_val(v)
                } else {
                    format!("{key}={}", crate::fmt_val(v))
                });
            }
            Ok(out.join("\n"))
        }
        [verb, key, value] if verb == "set" => {
            let changed = c.state_push(
                StateKey::Settings,
                &[(key.clone(), Val::Text(value.clone()))],
            )?;
            Ok(if changed.is_empty() {
                "unchanged".into()
            } else {
                format!("saved {key}; services apply settings asynchronously")
            })
        }
        _ => Err("usage: settings [list|get [KEY ...]|set KEY VALUE]".into()),
    }
}

pub fn gps(c: &mut Client, args: &[String]) -> Result<String, String> {
    status_only(args)?;
    let h = get(c, StateKey::Gps)?;
    let mut rows: Vec<(&str, String)> = vec![
        ("state", value(&h, "state")),
        ("fix", value(&h, "fix")),
        ("active", value(&h, "active")),
        (
            "satellites",
            format!(
                "{} used / {} visible",
                value(&h, "satellites-used"),
                value(&h, "satellites-visible")
            ),
        ),
    ];
    if matches!(value(&h, "fix").as_str(), "2d" | "3d") {
        rows.push(("latitude", value(&h, "latitude")));
        rows.push(("longitude", value(&h, "longitude")));
        rows.push(("altitude", scaled(&h, "altitude", 1.0, "m")));
        rows.push(("speed", scaled(&h, "speed", 1.0, "km/h")));
    }
    Ok(table::render(0, &rows))
}

// The bus exposes named fault sets, not set enumeration. Cover current service
// groups by default and allow an explicit group for future service diagnostics.
const FAULT_GROUPS: &[&str] = &[
    "vehicle",
    "engine-ecu",
    "battery:0",
    "battery:1",
    "aux-battery",
    "cb-battery",
    "internet",
    "keycard",
    "ble",
    "system",
];
pub fn faults(c: &mut Client, args: &[String]) -> Result<String, String> {
    let groups: Vec<&str> = if args.is_empty() {
        FAULT_GROUPS.to_vec()
    } else {
        args.iter().map(String::as_str).collect()
    };
    let rows = fault_rows(c, &groups)?;
    if rows.is_empty() {
        Ok(format!("none reported (groups: {})", groups.join(", ")))
    } else {
        Ok(table::render(0, &rows))
    }
}

/// `(group, code)` pairs for every reported fault in `groups`, in the bus's
/// own order.
fn fault_rows<'a>(c: &mut Client, groups: &'a [&'a str]) -> Result<Vec<(&'a str, String)>, String> {
    let mut rows = Vec::new();
    for group in groups {
        for code in c.set_all(&format!("{group}:fault"))? {
            rows.push((*group, code));
        }
    }
    Ok(rows)
}

/// The inline fault summary used by `status`; the same rows as `faults`, kept
/// on one line so the surrounding table stays aligned.
fn fault_summary(c: &mut Client) -> Result<String, String> {
    let rows = fault_rows(c, FAULT_GROUPS)?;
    Ok(if rows.is_empty() {
        format!("none reported (groups: {})", FAULT_GROUPS.join(", "))
    } else {
        rows.iter()
            .map(|(group, code)| format!("{group}: {code}"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

pub fn status(c: &mut Client) -> Result<String, String> {
    let vehicle = get(c, StateKey::Vehicle)?;
    let ecu = get(c, StateKey::EngineEcu)?;
    let internet = get(c, StateKey::Internet)?;
    let modem = get(c, StateKey::Modem)?;
    let gps = get(c, StateKey::Gps)?;
    let mut rows: Vec<(&str, String)> = vec![
        (
            "Vehicle",
            format!(
                "{} | kickstand: {} | seatbox: {} | steering: {}",
                value(&vehicle, "state"),
                value(&vehicle, "kickstand"),
                value(&vehicle, "seatbox:lock"),
                value(&vehicle, "handlebar:lock-sensor")
            ),
        ),
        (
            "Motor",
            format!(
                "speed {} | odometer {}",
                scaled(&ecu, "speed", 1.0, "km/h"),
                scaled(&ecu, "odometer", 1000.0, "km")
            ),
        ),
    ];
    for (label, key) in [
        ("Battery 0", StateKey::Battery0),
        ("Battery 1", StateKey::Battery1),
        ("Aux battery", StateKey::AuxBattery),
        ("CB battery", StateKey::CbBattery),
    ] {
        let h = get(c, key)?;
        let summary = if value(&h, "present") == "false" {
            "not present".into()
        } else if h.is_empty() {
            "unknown (no published data)".into()
        } else {
            format!(
                "{} | charge {}",
                value(
                    &h,
                    if matches!(key, StateKey::AuxBattery | StateKey::CbBattery) {
                        "charge-status"
                    } else {
                        "state"
                    }
                ),
                scaled(&h, "charge", 1.0, "%")
            )
        };
        rows.push((label, summary));
    }
    rows.push((
        "Cellular",
        format!(
            "SIM {} | registration {} | bearer {} | internet {}",
            value(&modem, "sim-state"),
            value(&modem, "registration"),
            value(&internet, "modem-state"),
            value(&internet, "status")
        ),
    ));
    rows.push((
        "GPS",
        format!(
            "{} | fix {} | satellites {} used / {} visible",
            value(&gps, "state"),
            value(&gps, "fix"),
            value(&gps, "satellites-used"),
            value(&gps, "satellites-visible")
        ),
    ));
    rows.push(("Faults", fault_summary(c)?));
    Ok(table::render(0, &rows))
}
