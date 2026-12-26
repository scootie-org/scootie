//! Operational commands over the owner-controlled bus API.

use std::collections::BTreeMap;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, ReadOp, ReadResult};
use scootie_bus::state_keys_capnp::StateKey;
use serde_json::{json, Map, Value};

use crate::style::{format_temp, format_temp_num, visible_len, Style};
use crate::{pretty_json, raw_value, table, val_to_json, CliError, RenderCtx};

fn parse_f64(h: &Hash, name: &str) -> Option<f64> {
    raw_value(h, name)?
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
}

fn scaled_num(h: &Hash, name: &str, divisor: f64) -> Option<f64> {
    parse_f64(h, name).map(|n| n / divisor)
}

fn scaled_opt(h: &Hash, name: &str, divisor: f64, unit: &str) -> Option<String> {
    scaled_num(h, name, divisor).map(|n| format!("{n:.2} {unit}"))
}

fn get(c: &mut Client, key: StateKey) -> Result<Hash, CliError> {
    c.state_get(key)
        .map_err(|e| CliError::Runtime(format!("{}: {e}", scootie_bus::state_key_wire(key))))
}

fn status_only(args: &[String]) -> Result<(), CliError> {
    if args.is_empty() || args == ["status"] {
        Ok(())
    } else {
        Err(CliError::Usage(
            "expected no argument or 'status'".to_string(),
        ))
    }
}

fn fmt_brake(val: Option<&str>, style: Style) -> String {
    match val {
        Some("on") => style.yellow_bold("on"),
        Some("off") => style.dim("off"),
        Some(other) => other.to_string(),
        None => style.missing(),
    }
}

fn fmt_capacity(h: &Hash, divisor: f64, style: Style) -> String {
    let rem = scaled_opt(h, "remaining-capacity", divisor, "Ah");
    let full = scaled_opt(h, "full-capacity", divisor, "Ah");
    match (rem, full) {
        (None, None) => style.missing(),
        (r, f) => format!(
            "{} / {}",
            r.unwrap_or_else(|| style.missing()),
            f.unwrap_or_else(|| style.missing())
        ),
    }
}

fn fmt_pack_temperature(h: &Hash, style: Style) -> String {
    let temps: [Option<f64>; 4] = [
        parse_f64(h, "temperature:0"),
        parse_f64(h, "temperature:1"),
        parse_f64(h, "temperature:2"),
        parse_f64(h, "temperature:3"),
    ];
    let state = raw_value(h, "temperature-state");
    let known: Vec<f64> = temps.iter().copied().flatten().collect();

    if !known.is_empty() {
        let mean = known.iter().sum::<f64>() / (known.len() as f64);
        let list: Vec<String> = temps
            .iter()
            .map(|t| match t {
                Some(v) => format_temp_num(*v),
                None => style.missing(),
            })
            .collect();
        let base = format!("{} [{}]", format_temp(mean), list.join(", "));
        match state.as_deref() {
            Some(st) => format!("{base} ({})", style.status_text(st)),
            None => base,
        }
    } else if let Some(st) = state.as_deref() {
        style.status(st)
    } else {
        style.missing()
    }
}

fn fmt_satellites(h: &Hash, style: Style) -> String {
    let used = raw_value(h, "satellites-used");
    let visible = raw_value(h, "satellites-visible");
    match (used, visible) {
        (None, None) => style.missing(),
        (u, v) => format!(
            "{} used / {} visible",
            u.unwrap_or_else(|| style.missing()),
            v.unwrap_or_else(|| style.missing())
        ),
    }
}

fn battery_title(id: &str) -> &'static str {
    match id {
        "0" => "Battery 0",
        "1" => "Battery 1",
        "aux" => "Aux Battery",
        _ => "CB Battery",
    }
}

fn battery_key(id: &str) -> StateKey {
    match id {
        "0" => StateKey::Battery0,
        "1" => StateKey::Battery1,
        "aux" => StateKey::AuxBattery,
        _ => StateKey::CbBattery,
    }
}

fn battery_state_field(id: &str) -> &'static str {
    if matches!(id, "aux" | "cb") {
        "charge-status"
    } else {
        "state"
    }
}

fn battery_json(c: &mut Client, id: &str, h: &Hash) -> Result<Value, CliError> {
    let mut obj = Map::new();
    obj.insert("published".into(), json!(!h.is_empty()));
    let present = raw_value(h, "present");
    if id != "aux" {
        obj.insert(
            "present".into(),
            match present.as_deref() {
                Some("true") => json!(true),
                Some("false") => json!(false),
                _ => Value::Null,
            },
        );
    }
    if !h.is_empty() && present.as_deref() != Some("false") {
        obj.insert("state".into(), json!(raw_value(h, battery_state_field(id))));
        obj.insert("charge_percent".into(), json!(parse_f64(h, "charge")));
        let v_field = if id == "cb" {
            "cell-voltage"
        } else {
            "voltage"
        };
        let v_div = if id == "cb" { 1_000_000.0 } else { 1000.0 };
        obj.insert("voltage_v".into(), json!(scaled_num(h, v_field, v_div)));
        if id != "aux" {
            obj.insert("current_a".into(), json!(scaled_num(h, "current", v_div)));
            obj.insert(
                "health_percent".into(),
                json!(parse_f64(h, "state-of-health")),
            );
            obj.insert("cycles".into(), json!(raw_value(h, "cycle-count")));
            obj.insert(
                "remaining_capacity_ah".into(),
                json!(scaled_num(h, "remaining-capacity", v_div)),
            );
            obj.insert(
                "full_capacity_ah".into(),
                json!(scaled_num(h, "full-capacity", v_div)),
            );
            if id == "cb" {
                obj.insert("temperature_c".into(), json!(parse_f64(h, "temperature")));
            } else {
                let sensors: Vec<Option<f64>> = (0..4)
                    .map(|i| parse_f64(h, &format!("temperature:{i}")))
                    .collect();
                obj.insert("temperatures_c".into(), json!(sensors));
                obj.insert(
                    "temperature_state".into(),
                    json!(raw_value(h, "temperature-state")),
                );
                obj.insert("serial".into(), json!(raw_value(h, "serial-number")));
                obj.insert("firmware".into(), json!(raw_value(h, "fw-version")));
            }
        }
    }
    if matches!(id, "0" | "1") {
        let faults = c.set_all(&format!("battery:{id}:fault"))?;
        obj.insert(
            "power_confirmed_off".into(),
            match raw_value(h, "power-confirmed-off").as_deref() {
                Some("true") => json!(true),
                Some("false") => json!(false),
                _ => Value::Null,
            },
        );
        obj.insert("faults".into(), json!(faults));
    }
    Ok(Value::Object(obj))
}

pub fn batteries(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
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
        return Err(CliError::Usage("battery IDs: 0, 1, aux, cb".into()));
    }

    if ctx.json {
        let mut out = Map::new();
        for id in ids {
            let h = get(c, battery_key(id))?;
            out.insert(id.to_string(), battery_json(c, id, &h)?);
        }
        return pretty_json(&Value::Object(out));
    }

    let style = ctx.style;
    let mut sections = Vec::new();
    for id in ids {
        let h = get(c, battery_key(id))?;
        let present = raw_value(&h, "present");
        let state = raw_value(&h, battery_state_field(id));

        let subtitle = if present.as_deref() == Some("false") {
            Some(style.dim("not present"))
        } else if h.is_empty() {
            Some(style.dim("no data"))
        } else {
            state.as_deref().map(|st| style.status(st))
        };

        let mut rows: Vec<(&str, String)> = Vec::new();
        if h.is_empty() {
            rows.push(("Status", style.dim("no published data")));
        } else {
            if id != "aux" {
                rows.push(("Present", style.bool_status(present.as_deref(), false)));
            }
            if present.as_deref() != Some("false") {
                rows.push((
                    "State",
                    state
                        .as_deref()
                        .map(|s| style.status(s))
                        .unwrap_or_else(|| style.missing()),
                ));
                rows.push((
                    "Charge",
                    parse_f64(&h, "charge")
                        .map(|pct| style.charge_bar(pct))
                        .unwrap_or_else(|| style.missing()),
                ));
                rows.push((
                    "Voltage",
                    scaled_opt(
                        &h,
                        if id == "cb" {
                            "cell-voltage"
                        } else {
                            "voltage"
                        },
                        if id == "cb" { 1_000_000.0 } else { 1000.0 },
                        "V",
                    )
                    .unwrap_or_else(|| style.missing()),
                ));
                if id != "aux" {
                    let div = if id == "cb" { 1_000_000.0 } else { 1000.0 };
                    rows.push((
                        "Current",
                        scaled_opt(&h, "current", div, "A").unwrap_or_else(|| style.missing()),
                    ));
                    rows.push((
                        "Health",
                        parse_f64(&h, "state-of-health")
                            .map(|pct| style.percent_colored(pct, 80.0, 50.0))
                            .unwrap_or_else(|| style.missing()),
                    ));
                    rows.push((
                        "Cycles",
                        raw_value(&h, "cycle-count").unwrap_or_else(|| style.missing()),
                    ));
                    rows.push(("Capacity", fmt_capacity(&h, div, style)));
                    if id == "cb" {
                        rows.push((
                            "Temperature",
                            parse_f64(&h, "temperature")
                                .map(format_temp)
                                .unwrap_or_else(|| style.missing()),
                        ));
                    } else {
                        rows.push(("Temperature", fmt_pack_temperature(&h, style)));
                        rows.push((
                            "Serial",
                            raw_value(&h, "serial-number").unwrap_or_else(|| style.missing()),
                        ));
                        rows.push((
                            "Firmware",
                            raw_value(&h, "fw-version")
                                .map(|v| style.bold(&v))
                                .unwrap_or_else(|| style.missing()),
                        ));
                    }
                }
            }
        }
        if matches!(id, "0" | "1") {
            // Presence is not proof that an energized pack was powered off.
            // Keep fault and shutdown evidence visible even after removal.
            let faults = c.set_all(&format!("battery:{id}:fault"))?;
            rows.push((
                "Power confirmed off",
                style.bool_status(raw_value(&h, "power-confirmed-off").as_deref(), true),
            ));
            rows.push((
                "Faults",
                if faults.is_empty() {
                    style.badge_ok("none")
                } else {
                    let group = format!("battery:{id}");
                    let formatted: Vec<String> = faults
                        .iter()
                        .map(|code| match fault_description(&group, code) {
                            Some(desc) => format!("{code} ({desc})"),
                            None => code.clone(),
                        })
                        .collect();
                    style.badge_err(&formatted.join(", "))
                },
            ));
        }
        sections.push(table::section(
            style,
            battery_title(id),
            subtitle.as_deref(),
            &rows,
        ));
    }
    Ok(sections.join("\n\n"))
}

pub fn version(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    status_only(args)?;
    let mut hashes = c
        .state_get_many(&[
            StateKey::VersionMdb,
            StateKey::VersionDbc,
            StateKey::System,
            StateKey::EngineEcu,
            StateKey::Battery0,
            StateKey::Battery1,
            StateKey::Ota,
        ])
        .map_err(|e| CliError::Runtime(format!("version: {e}")))?
        .into_iter();
    let mdb = hashes.next().unwrap_or_default();
    let dbc = hashes.next().unwrap_or_default();
    let system = hashes.next().unwrap_or_default();
    let ecu = hashes.next().unwrap_or_default();
    let bat0 = hashes.next().unwrap_or_default();
    let bat1 = hashes.next().unwrap_or_default();
    let ota = hashes.next().unwrap_or_default();

    let board_ver = |h: &Hash| raw_value(h, "version").or_else(|| raw_value(h, "version_id"));
    let bat_ver = |h: &Hash| {
        if raw_value(h, "present").as_deref() == Some("false") {
            Some("not present".to_string())
        } else {
            raw_value(h, "fw-version")
        }
    };

    if ctx.json {
        let board_json = |h: &Hash| {
            json!({
                "version": board_ver(h),
                "kernel_release": raw_value(h, "kernel_release"),
                "kernel_check": raw_value(h, "kernel_check"),
                "kernel_check_detail": raw_value(h, "kernel_check_detail"),
            })
        };
        let ota_json = |comp: &str| {
            let mut obj = Map::new();
            obj.insert(
                "status".into(),
                json!(raw_value(&ota, &format!("status:{comp}"))),
            );
            obj.insert(
                "update_version".into(),
                json!(raw_value(&ota, &format!("update-version:{comp}"))),
            );
            obj.insert(
                "installed_version".into(),
                json!(raw_value(&ota, &format!("installed-version:{comp}"))),
            );
            obj.insert(
                "error".into(),
                json!(raw_value(&ota, &format!("error:{comp}"))),
            );
            obj.insert(
                "error_message".into(),
                json!(raw_value(&ota, &format!("error-message:{comp}"))),
            );
            if comp == "dbc" {
                if let Some(origin) = raw_value(&ota, "state-origin:dbc") {
                    obj.insert("state_origin".into(), json!(origin));
                }
                if let Some(res) = raw_value(&ota, "preflight-result:dbc") {
                    obj.insert("preflight_result".into(), json!(res));
                }
                if let Some(ver) = raw_value(&ota, "preflight-version:dbc") {
                    obj.insert("preflight_version".into(), json!(ver));
                }
                if let Some(ts) = raw_value(&ota, "preflight-time:dbc") {
                    obj.insert("preflight_time".into(), json!(ts));
                }
            }
            Value::Object(obj)
        };
        return pretty_json(&json!({
            "mdb": board_json(&mdb),
            "dbc": board_json(&dbc),
            "nrf": raw_value(&system, "nrf-fw-version"),
            "ecu": raw_value(&ecu, "fw-version"),
            "battery_0": bat_ver(&bat0),
            "battery_1": bat_ver(&bat1),
            "ota": {
                "mdb": ota_json("mdb"),
                "dbc": ota_json("dbc"),
            },
        }));
    }

    let style = ctx.style;
    let mut comp_rows: Vec<(&str, String)> = Vec::new();
    let dbc_cached = raw_value(&ota, "state-origin:dbc").as_deref() == Some("cached");
    for (label, h) in [("MDB", &mdb), ("DBC", &dbc)] {
        comp_rows.push((
            label,
            board_ver(h)
                .map(|v| {
                    if label == "DBC" && dbc_cached {
                        format!("{} {}", style.bold(&v), style.dim("(cached)"))
                    } else {
                        style.bold(&v)
                    }
                })
                .unwrap_or_else(|| style.missing()),
        ));
        if let Some(rel) = raw_value(h, "kernel_release") {
            comp_rows.push(("  Kernel release", rel));
        }
        if let Some(chk) = raw_value(h, "kernel_check") {
            comp_rows.push(("  Kernel check", style.status(&chk)));
        }
        if let Some(detail) = raw_value(h, "kernel_check_detail") {
            comp_rows.push(("  Kernel detail", detail));
        }
    }
    comp_rows.push((
        "nRF",
        raw_value(&system, "nrf-fw-version")
            .map(|v| style.bold(&v))
            .unwrap_or_else(|| style.missing()),
    ));
    comp_rows.push((
        "ECU",
        raw_value(&ecu, "fw-version")
            .map(|v| style.bold(&v))
            .unwrap_or_else(|| style.missing()),
    ));
    for (label, h) in [("Battery 0", &bat0), ("Battery 1", &bat1)] {
        let val = if raw_value(h, "present").as_deref() == Some("false") {
            style.dim("not present")
        } else {
            raw_value(h, "fw-version")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing())
        };
        comp_rows.push((label, val));
    }

    let mut ota_rows: Vec<(&str, String)> = Vec::new();
    for (label, comp) in [("OTA (MDB)", "mdb"), ("OTA (DBC)", "dbc")] {
        let status = raw_value(&ota, &format!("status:{comp}"))
            .map(|s| style.status(&s))
            .unwrap_or_else(|| style.missing());
        ota_rows.push((label, status));
        if let Some(ver) = raw_value(&ota, &format!("update-version:{comp}")) {
            ota_rows.push(("  Update version", style.bold(&ver)));
        }
        if let Some(ver) = raw_value(&ota, &format!("installed-version:{comp}")) {
            if !ver.is_empty() {
                ota_rows.push(("  Installed version", style.bold(&ver)));
            }
        }
        if let Some(err) = raw_value(&ota, &format!("error:{comp}")) {
            ota_rows.push(("  Error", style.red_bold(&err)));
        }
        if let Some(msg) = raw_value(&ota, &format!("error-message:{comp}")) {
            ota_rows.push(("  Error detail", msg));
        }
        if comp == "dbc" {
            if let Some(res) = raw_value(&ota, "preflight-result:dbc") {
                let text = match raw_value(&ota, "preflight-version:dbc") {
                    Some(ver) if !ver.is_empty() => format!("{res} {ver}"),
                    _ => res,
                };
                ota_rows.push(("  MDB preflight", text));
            }
        }
    }

    let shared_width = table::max_key_width(&comp_rows).max(table::max_key_width(&ota_rows));
    let parts = [
        table::section_with_width(style, "Versions", None, shared_width, &comp_rows),
        table::section_with_width(style, "OTA", None, shared_width, &ota_rows),
    ];
    Ok(parts.join("\n\n"))
}

pub fn vehicle(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    match args.first().map(String::as_str) {
        Some("lock" | "unlock" | "open") if args.len() == 1 => command(c, &args[0], ctx.style),
        _ => {
            status_only(args)?;
            let h = get(c, StateKey::Vehicle)?;
            if ctx.json {
                return pretty_json(&json!({
                    "state": raw_value(&h, "state"),
                    "kickstand": raw_value(&h, "kickstand"),
                    "handlebar_lock": raw_value(&h, "handlebar:lock-sensor"),
                    "handlebar_position": raw_value(&h, "handlebar:position"),
                    "seatbox": raw_value(&h, "seatbox:lock"),
                    "left_brake": raw_value(&h, "brake:left"),
                    "right_brake": raw_value(&h, "brake:right"),
                }));
            }
            let style = ctx.style;
            let rows = [
                (
                    "State",
                    raw_value(&h, "state")
                        .map(|s| style.status(&s))
                        .unwrap_or_else(|| style.missing()),
                ),
                (
                    "Kickstand",
                    raw_value(&h, "kickstand").unwrap_or_else(|| style.missing()),
                ),
                (
                    "Handlebar lock",
                    raw_value(&h, "handlebar:lock-sensor")
                        .map(|s| style.status(&s))
                        .unwrap_or_else(|| style.missing()),
                ),
                (
                    "Handlebar position",
                    raw_value(&h, "handlebar:position").unwrap_or_else(|| style.missing()),
                ),
                (
                    "Seatbox",
                    raw_value(&h, "seatbox:lock")
                        .map(|s| style.status(&s))
                        .unwrap_or_else(|| style.missing()),
                ),
                (
                    "Left brake",
                    fmt_brake(raw_value(&h, "brake:left").as_deref(), style),
                ),
                (
                    "Right brake",
                    fmt_brake(raw_value(&h, "brake:right").as_deref(), style),
                ),
            ];
            Ok(table::section(style, "Vehicle", None, &rows))
        }
    }
}

pub fn modem(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    match args {
        [verb] if matches!(verb.as_str(), "enable" | "disable") => {
            c.queue_send("scooter:modem", verb.as_bytes())?;
            return Ok(format!(
                "modem {} request {}",
                ctx.style.bold(verb),
                ctx.style.green("sent")
            ));
        }
        [apn] if apn == "apn" => return apn_status(c, ctx),
        [apn, get_verb] if apn == "apn" && get_verb == "get" => return apn_status(c, ctx),
        [apn, set_verb, value] if apn == "apn" && set_verb == "set" => {
            c.state_push(
                StateKey::Settings,
                &[("cellular.apn".into(), Val::Text(value.clone()))],
            )?;
            return Ok(format!("APN setting {}", ctx.style.green("saved")));
        }
        _ => status_only(args)?,
    }
    let modem = get(c, StateKey::Modem)?;
    let internet = get(c, StateKey::Internet)?;
    let quality_pct = raw_value(&internet, "signal-quality")
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|p| *p <= 100);
    let healthy_context = raw_value(&modem, "power-state").as_deref() == Some("on")
        && matches!(
            raw_value(&modem, "sim-state").as_deref(),
            Some("present" | "ready")
        )
        && matches!(
            raw_value(&modem, "registration").as_deref(),
            Some("home" | "roaming")
        );
    let optional_state = |field| match modem.get(field) {
        Some(Val::Text(v)) if v.is_empty() && healthy_context => Some("none".to_string()),
        _ => raw_value(&modem, field),
    };
    let apn = match modem.get("apn") {
        Some(Val::Text(v)) if !v.is_empty() => Some(v.clone()),
        Some(Val::Text(_)) if raw_value(&modem, "apn-known").as_deref() == Some("true") => {
            Some("operator default".into())
        }
        _ => None,
    };

    let sim_lock = optional_state("sim-lock");
    let error_state = optional_state("error-state");

    if ctx.json {
        return pretty_json(&json!({
            "power_state": raw_value(&modem, "power-state"),
            "sim_status": raw_value(&modem, "sim-state"),
            "sim_lock": sim_lock,
            "registration": raw_value(&modem, "registration"),
            "connection_status": raw_value(&internet, "modem-state"),
            "internet_status": raw_value(&internet, "status"),
            "apn_profile": apn,
            "access_tech": raw_value(&internet, "access-tech"),
            "link_quality_percent": quality_pct,
            "ip_address": raw_value(&internet, "ip-address"),
            "error_state": error_state,
        }));
    }

    let style = ctx.style;
    let fmt_opt_none_ok = |opt: Option<String>, bad_is_err: bool| match opt.as_deref() {
        Some("none") => style.green("none"),
        Some(v) if bad_is_err => style.badge_err(v),
        Some(v) => style.status(v),
        None => style.missing(),
    };
    // The debounced dashboard connectivity flag intentionally lags outages.
    // Diagnostics show the current bearer and internet probe separately.
    let rows = vec![
        (
            "Power state",
            raw_value(&modem, "power-state")
                .map(|v| style.status(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "SIM status",
            raw_value(&modem, "sim-state")
                .map(|v| style.status(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        ("SIM lock", fmt_opt_none_ok(sim_lock, false)),
        (
            "Registration",
            raw_value(&modem, "registration")
                .map(|v| style.status(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Connection status",
            raw_value(&internet, "modem-state")
                .map(|v| style.status(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Internet status",
            raw_value(&internet, "status")
                .map(|v| style.status(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "APN (modem profile)",
            apn.unwrap_or_else(|| style.missing()),
        ),
        (
            "Access tech",
            raw_value(&internet, "access-tech").unwrap_or_else(|| style.missing()),
        ),
        (
            "Link quality",
            quality_pct
                .map(|p| style.percent_colored(f64::from(p), 50.0, 20.0))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "IP address",
            raw_value(&internet, "ip-address")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        ("Error state", fmt_opt_none_ok(error_state, true)),
    ];
    Ok(table::section(style, "Modem", None, &rows))
}

pub fn command(c: &mut Client, command: &str, style: Style) -> Result<String, CliError> {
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
        "{} request {}",
        style.bold(command),
        style.green("sent")
    ))
}

fn apn_status(c: &mut Client, ctx: RenderCtx) -> Result<String, CliError> {
    let settings = get(c, StateKey::Settings)?;
    let modem = get(c, StateKey::Modem)?;
    let configured_raw = match settings.get("cellular.apn") {
        Some(Val::Text(v)) => Some(v.clone()),
        _ => raw_value(&settings, "cellular.apn"),
    };
    let applied = match modem.get("apn") {
        Some(Val::Text(v)) if !v.is_empty() => Some(v.clone()),
        Some(Val::Text(_)) if raw_value(&modem, "apn-known").as_deref() == Some("true") => {
            Some("operator default".into())
        }
        _ => None,
    };

    if ctx.json {
        return pretty_json(&json!({
            "configured_apn": configured_raw,
            "modem_profile_apn": applied,
        }));
    }

    let style = ctx.style;
    let configured_fmt = match configured_raw.as_deref() {
        Some("") => style.dim("(empty)"),
        Some(v) => style.bold(v),
        None => style.missing(),
    };
    Ok(table::section(
        style,
        "Modem APN",
        None,
        &[
            ("Configured APN", configured_fmt),
            (
                "Modem profile APN",
                applied.unwrap_or_else(|| style.missing()),
            ),
        ],
    ))
}

fn fmt_setting_val(v: &Val, style: Style) -> String {
    match v {
        Val::Text(s) if s.is_empty() => style.dim("(empty)"),
        Val::Text(s) => s.clone(),
        Val::Bool(true) => style.green("true"),
        Val::Bool(false) => style.dim("false"),
        Val::Int(i) => i.to_string(),
        Val::Float(f) => f.to_string(),
        Val::Absent => style.dim("<deleted>"),
    }
}

fn render_settings_grouped(h: &Hash, style: Style) -> String {
    let mut groups: BTreeMap<&str, Vec<(&str, String)>> = BTreeMap::new();
    for (k, v) in h {
        let prefix = k.split_once('.').map(|(p, _)| p).unwrap_or("general");
        groups
            .entry(prefix)
            .or_default()
            .push((k.as_str(), fmt_setting_val(v, style)));
    }
    if groups.is_empty() {
        return table::section(style, "Settings", None, &[("Status", style.dim("empty"))]);
    }
    groups
        .into_iter()
        .map(|(prefix, rows)| table::section(style, prefix, None, &rows))
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn settings(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    match args {
        [] => {
            let h = get(c, StateKey::Settings)?;
            if ctx.json {
                pretty_json(&crate::hash_to_json(&h))
            } else {
                Ok(render_settings_grouped(&h, ctx.style))
            }
        }
        [verb] if matches!(verb.as_str(), "list" | "get") => {
            let h = get(c, StateKey::Settings)?;
            if ctx.json {
                pretty_json(&crate::hash_to_json(&h))
            } else {
                Ok(render_settings_grouped(&h, ctx.style))
            }
        }
        [verb, keys @ ..] if verb == "get" => {
            let h = get(c, StateKey::Settings)?;
            if ctx.json {
                let mut obj = Map::new();
                for key in keys {
                    let v = h
                        .get(key)
                        .ok_or_else(|| CliError::Runtime(format!("setting not found: {key}")))?;
                    obj.insert(key.clone(), val_to_json(v));
                }
                return pretty_json(&Value::Object(obj));
            }
            if keys.len() == 1 {
                let key = &keys[0];
                let v = h
                    .get(key)
                    .ok_or_else(|| CliError::Runtime(format!("setting not found: {key}")))?;
                // Single-key get stays bare and script-friendly (zero ANSI).
                return Ok(crate::fmt_val(v));
            }
            let mut rows: Vec<(&str, String)> = Vec::with_capacity(keys.len());
            for key in keys {
                let v = h
                    .get(key)
                    .ok_or_else(|| CliError::Runtime(format!("setting not found: {key}")))?;
                rows.push((key.as_str(), fmt_setting_val(v, ctx.style)));
            }
            Ok(table::render(0, &rows))
        }
        [verb, key, value] if verb == "set" => {
            let changed = c.state_push(
                StateKey::Settings,
                &[(key.clone(), Val::Text(value.clone()))],
            )?;
            Ok(if changed.is_empty() {
                ctx.style.dim("unchanged")
            } else {
                format!(
                    "{} {}; services apply settings asynchronously",
                    ctx.style.green_bold("saved"),
                    ctx.style.bold(key)
                )
            })
        }
        _ => Err(CliError::Usage(
            "usage: settings [list|get [KEY ...]|set KEY VALUE]".into(),
        )),
    }
}

pub fn gps(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    status_only(args)?;
    let h = get(c, StateKey::Gps)?;
    let fix = raw_value(&h, "fix");
    let has_fix = matches!(fix.as_deref(), Some("2d" | "3d"));

    if ctx.json {
        let mut obj = Map::new();
        obj.insert("state".into(), json!(raw_value(&h, "state")));
        obj.insert("fix".into(), json!(fix));
        obj.insert(
            "active".into(),
            match raw_value(&h, "active").as_deref() {
                Some("true") => json!(true),
                Some("false") => json!(false),
                _ => Value::Null,
            },
        );
        obj.insert(
            "satellites_used".into(),
            json!(raw_value(&h, "satellites-used").and_then(|v| v.parse::<i64>().ok())),
        );
        obj.insert(
            "satellites_visible".into(),
            json!(raw_value(&h, "satellites-visible").and_then(|v| v.parse::<i64>().ok())),
        );
        if has_fix {
            obj.insert("latitude".into(), json!(raw_value(&h, "latitude")));
            obj.insert("longitude".into(), json!(raw_value(&h, "longitude")));
            obj.insert("altitude_m".into(), json!(scaled_num(&h, "altitude", 1.0)));
            obj.insert("speed_kmh".into(), json!(scaled_num(&h, "speed", 1.0)));
        }
        return pretty_json(&Value::Object(obj));
    }

    let style = ctx.style;
    let mut rows: Vec<(&str, String)> = vec![
        (
            "State",
            raw_value(&h, "state")
                .map(|s| style.status(&s))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Fix",
            fix.as_deref()
                .map(|s| style.status(s))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Active",
            style.bool_status(raw_value(&h, "active").as_deref(), false),
        ),
        ("Satellites", fmt_satellites(&h, style)),
    ];
    if has_fix {
        rows.push((
            "Latitude",
            raw_value(&h, "latitude")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing()),
        ));
        rows.push((
            "Longitude",
            raw_value(&h, "longitude")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing()),
        ));
        rows.push((
            "Altitude",
            scaled_opt(&h, "altitude", 1.0, "m").unwrap_or_else(|| style.missing()),
        ));
        rows.push((
            "Speed",
            scaled_opt(&h, "speed", 1.0, "km/h").unwrap_or_else(|| style.missing()),
        ));
    }
    Ok(table::section(style, "GPS", None, &rows))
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

/// Human-readable description for a known `(group, code)` fault pair.
fn fault_description(group: &str, code: &str) -> Option<&'static str> {
    match group {
        "vehicle" => match code {
            "2" => Some("Steering unlock failed"),
            "3" => Some("Engine power output failed"),
            "4" => Some("Dashboard power output failed"),
            "5" => Some("Engine brake output failed"),
            "6" => Some("Seatbox lock output failed"),
            "7" => Some("ECU held unpowered"),
            "9" => Some("Mandatory vehicle hardware unavailable"),
            "20" => Some("Saved vehicle state restore refused"),
            _ => None,
        },
        "ble" => match code {
            "1" => Some("nRF52 UART serial link failure"),
            "2" => Some("nRF52 initialization failed"),
            "3" => Some("nRF52 firmware update failed"),
            _ => None,
        },
        "engine-ecu" => match code {
            "1" => Some("Battery over-voltage"),
            "2" => Some("Battery under-voltage"),
            "3" => Some("Motor short-circuit"),
            "4" => Some("Motor stalled"),
            "5" => Some("Hall sensor abnormal"),
            "6" => Some("MOSFET check error"),
            "7" => Some("Motor open-circuit"),
            "10" => Some("Power-on self-check error"),
            "11" => Some("Over-temperature"),
            "12" => Some("Throttle abnormal"),
            "13" => Some("Motor temperature protection"),
            "14" => Some("Throttle active at power up"),
            "16" => Some("Internal 15V abnormal"),
            "20" => Some("ECU communication lost"),
            _ => None,
        },
        "battery:0" | "battery:1" => match code {
            "1" => Some("High temperature during charging"),
            "2" => Some("Low temperature during charging"),
            "3" => Some("High temperature during discharge"),
            "4" => Some("Low temperature during discharge"),
            "5" => Some("Signal wire disconnected"),
            "6" => Some("Critical temperature level"),
            "7" => Some("Battery pack overvoltage"),
            "8" => Some("Power transistor overheating"),
            "9" => Some("Cell overvoltage"),
            "10" => Some("Battery pack undervoltage"),
            "11" => Some("Cell undervoltage"),
            "12" => Some("Charging overcurrent"),
            "13" => Some("Discharge overcurrent"),
            "14" => Some("Short circuit detected"),
            "15" => Some("Reserved fault 1"),
            "16" => Some("Reserved fault 2"),
            "32" => Some("Battery not responding to commands"),
            "33" => Some("Battery data unavailable"),
            "34" => Some("Battery communication failed"),
            "35" => Some("NFC reader malfunction"),
            _ => None,
        },
        "cb-battery" => match code {
            "alert:0" => Some("Minimum current alert threshold exceeded"),
            "alert:1" => Some("Maximum current alert threshold exceeded"),
            "alert:2" => Some("Minimum voltage alert threshold exceeded"),
            "alert:3" => Some("Maximum voltage alert threshold exceeded"),
            "alert:4" => Some("Minimum temperature alert threshold exceeded"),
            "alert:5" => Some("Maximum temperature alert threshold exceeded"),
            "alert:6" => Some("Minimum SOC alert threshold exceeded"),
            "alert:7" => Some("Maximum SOC alert threshold exceeded"),
            "fault:0" => Some("Discharging fault"),
            "fault:1" => Some("Charging fault"),
            "fault:2" => Some("Charge FET short detected"),
            "fault:3" => Some("Discharge FET short detected"),
            "fault:4" => Some("FET open failure"),
            _ => None,
        },
        "internet" => match code {
            "1" => Some("Modem recovery failed"),
            "2" => Some("Modem unavailable"),
            "3" => Some("GPS unavailable"),
            "4" => Some("DNS unavailable"),
            _ => None,
        },
        "keycard" => match code {
            "1" => Some("NFC reader unavailable"),
            _ => None,
        },
        "system" => match code {
            "data-store-unwritable" => Some("Settings store unwritable"),
            _ => None,
        },
        _ => None,
    }
}

fn format_fault(style: Style, group: &str, code: &str) -> String {
    match fault_description(group, code) {
        Some(desc) => format!("{}  {desc}", style.badge_err(code)),
        None => style.badge_err(code),
    }
}

fn fault_json(group: &str, code: &str) -> Value {
    json!({
        "group": group,
        "code": code,
        "description": fault_description(group, code),
    })
}

pub fn faults(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    let groups: Vec<&str> = if args.is_empty() {
        FAULT_GROUPS.to_vec()
    } else {
        args.iter().map(String::as_str).collect()
    };
    let rows = fault_rows(c, &groups)?;

    if ctx.json {
        let items: Vec<Value> = rows.iter().map(|(g, code)| fault_json(g, code)).collect();
        return pretty_json(&json!({
            "groups": groups,
            "faults": items,
        }));
    }

    let style = ctx.style;
    if rows.is_empty() {
        Ok(table::section(
            style,
            "Faults",
            None,
            &[
                ("Status", style.badge_ok("none reported")),
                ("Groups", style.dim(&groups.join(", "))),
            ],
        ))
    } else {
        let styled: Vec<(&str, String)> = rows
            .into_iter()
            .map(|(g, code)| (g, format_fault(style, g, &code)))
            .collect();
        Ok(table::section(style, "Faults", None, &styled))
    }
}

/// `(group, code)` pairs for every reported fault in `groups`, in the bus's
/// own order.
fn fault_rows<'a>(
    c: &mut Client,
    groups: &'a [&'a str],
) -> Result<Vec<(&'a str, String)>, CliError> {
    let sets: Vec<String> = groups.iter().map(|g| format!("{g}:fault")).collect();
    let set_refs: Vec<&str> = sets.iter().map(String::as_str).collect();
    let all = c.set_all_many(&set_refs)?;
    let mut rows = Vec::new();
    for (group, codes) in groups.iter().zip(all) {
        for code in codes {
            rows.push((*group, code));
        }
    }
    Ok(rows)
}

fn pad_visible(s: &str, target_width: usize) -> String {
    let len = visible_len(s);
    if len >= target_width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(target_width - len))
    }
}

pub fn status(c: &mut Client, ctx: RenderCtx) -> Result<String, CliError> {
    let mut ops = Vec::with_capacity(10 + FAULT_GROUPS.len());
    for key in [
        StateKey::Vehicle,
        StateKey::EngineEcu,
        StateKey::Internet,
        StateKey::Modem,
        StateKey::Gps,
        StateKey::System,
        StateKey::Battery0,
        StateKey::Battery1,
        StateKey::AuxBattery,
        StateKey::CbBattery,
    ] {
        ops.push(ReadOp::StateGet(key));
    }
    for group in FAULT_GROUPS {
        ops.push(ReadOp::SetAll(format!("{group}:fault")));
    }
    let mut results = c.read_batch(&ops)?.into_iter();
    let mut next_state = || match results.next() {
        Some(ReadResult::State(h)) => h,
        _ => Hash::new(),
    };
    let vehicle = next_state();
    let ecu = next_state();
    let internet = next_state();
    let modem = next_state();
    let gps = next_state();
    let system = next_state();
    let bat_hashes = [
        ("0", "Battery 0", next_state()),
        ("1", "Battery 1", next_state()),
        ("aux", "Aux Battery", next_state()),
        ("cb", "CB Battery", next_state()),
    ];
    let mut active_faults = Vec::new();
    for group in FAULT_GROUPS {
        if let Some(ReadResult::Set(codes)) = results.next() {
            for code in codes {
                active_faults.push((*group, code));
            }
        }
    }

    if ctx.json {
        let mut bats = Map::new();
        for (id, _, h) in &bat_hashes {
            let present = raw_value(h, "present");
            let state = raw_value(h, battery_state_field(id));
            let charge = parse_f64(h, "charge");
            bats.insert(
                (*id).to_string(),
                json!({
                    "published": !h.is_empty(),
                    "present": match present.as_deref() {
                        Some("true") => json!(true),
                        Some("false") => json!(false),
                        _ => Value::Null,
                    },
                    "state": state,
                    "charge_percent": charge,
                }),
            );
        }
        let fault_items: Vec<Value> = active_faults
            .iter()
            .map(|(g, code)| fault_json(g, code))
            .collect();
        return pretty_json(&json!({
            "vehicle": {
                "state": raw_value(&vehicle, "state"),
                "kickstand": raw_value(&vehicle, "kickstand"),
                "seatbox": raw_value(&vehicle, "seatbox:lock"),
                "steering": raw_value(&vehicle, "handlebar:lock-sensor"),
                "speed_kmh": scaled_num(&ecu, "speed", 1.0),
                "odometer_km": scaled_num(&ecu, "odometer", 1000.0),
            },
            "map": {
                "version": raw_value(&system, "map-version"),
                "region": raw_value(&system, "map-region"),
            },
            "batteries": bats,
            "connectivity": {
                "cellular": {
                    "sim": raw_value(&modem, "sim-state"),
                    "registration": raw_value(&modem, "registration"),
                    "bearer": raw_value(&internet, "modem-state"),
                    "internet": raw_value(&internet, "status"),
                },
                "gps": {
                    "state": raw_value(&gps, "state"),
                    "fix": raw_value(&gps, "fix"),
                    "satellites_used": raw_value(&gps, "satellites-used").and_then(|v| v.parse::<i64>().ok()),
                    "satellites_visible": raw_value(&gps, "satellites-visible").and_then(|v| v.parse::<i64>().ok()),
                },
            },
            "faults": fault_items,
        }));
    }

    let style = ctx.style;
    let vehicle_rows = [
        (
            "State",
            raw_value(&vehicle, "state")
                .map(|s| style.status(&s))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Kickstand",
            raw_value(&vehicle, "kickstand").unwrap_or_else(|| style.missing()),
        ),
        (
            "Seatbox",
            raw_value(&vehicle, "seatbox:lock")
                .map(|s| style.status(&s))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Steering",
            raw_value(&vehicle, "handlebar:lock-sensor")
                .map(|s| style.status(&s))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Speed",
            scaled_opt(&ecu, "speed", 1.0, "km/h")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Odometer",
            scaled_opt(&ecu, "odometer", 1000.0, "km").unwrap_or_else(|| style.missing()),
        ),
    ];

    // `[██████████] 100%` is 17 visible characters wide; pad the bar column so
    // the trailing status badge aligns across all battery rows.
    const BAR_COL_WIDTH: usize = 17;
    let mut battery_rows: Vec<(&str, String)> = Vec::with_capacity(4);
    for (id, label, h) in &bat_hashes {
        let present = raw_value(h, "present");
        let summary = if present.as_deref() == Some("false") {
            style.dim("not present")
        } else if h.is_empty() {
            style.missing()
        } else {
            let st = raw_value(h, battery_state_field(id));
            let bar = parse_f64(h, "charge").map(|pct| style.charge_bar(pct));
            match (bar, st.as_deref()) {
                (Some(b), Some(s)) => {
                    format!("{}  {}", pad_visible(&b, BAR_COL_WIDTH), style.status(s))
                }
                (Some(b), None) => b,
                (None, Some(s)) => style.status(s),
                (None, None) => style.missing(),
            }
        };
        battery_rows.push((label, summary));
    }

    let sep = format!(" {} ", style.dim("·"));
    let cellular_summary = if modem.is_empty() && internet.is_empty() {
        style.missing()
    } else {
        let part = |label: &str, opt: Option<String>| {
            let val = opt
                .as_deref()
                .map(|v| style.status_text(v))
                .unwrap_or_else(|| style.missing());
            format!("{label} {val}")
        };
        [
            part("SIM", raw_value(&modem, "sim-state")),
            part("reg", raw_value(&modem, "registration")),
            part("bearer", raw_value(&internet, "modem-state")),
            part("internet", raw_value(&internet, "status")),
        ]
        .join(&sep)
    };

    let gps_summary = if gps.is_empty() {
        style.missing()
    } else {
        let st = raw_value(&gps, "state")
            .map(|v| style.status_text(&v))
            .unwrap_or_else(|| style.missing());
        let fix = raw_value(&gps, "fix")
            .map(|v| style.status_text(&v))
            .unwrap_or_else(|| style.missing());
        let sats = fmt_satellites(&gps, style);
        [st, format!("fix {fix}"), format!("satellites {sats}")].join(&sep)
    };

    let conn_rows = [("Cellular", cellular_summary), ("GPS", gps_summary)];
    let map_rows = [
        (
            "Map version",
            raw_value(&system, "map-version")
                .map(|v| style.bold(&v))
                .unwrap_or_else(|| style.missing()),
        ),
        (
            "Map region",
            raw_value(&system, "map-region").unwrap_or_else(|| style.missing()),
        ),
    ];

    let fault_section = if active_faults.is_empty() {
        table::section(style, "Faults", None, &[("Active", style.badge_ok("none"))])
    } else {
        let styled: Vec<(&str, String)> = active_faults
            .into_iter()
            .map(|(g, code)| (g, format_fault(style, g, &code)))
            .collect();
        table::section(style, "Faults", None, &styled)
    };

    let sections = [
        table::section(style, "Vehicle", None, &vehicle_rows),
        table::section(style, "Map", None, &map_rows),
        table::section(style, "Batteries", None, &battery_rows),
        table::section(style, "Connectivity", None, &conn_rows),
        fault_section,
    ];
    Ok(sections.join("\n\n"))
}
