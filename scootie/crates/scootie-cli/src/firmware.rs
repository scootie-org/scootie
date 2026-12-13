//! `scootie-cli firmware ...` — the nRF52 firmware commands.
//!
//! `firmware force-install <path>` names one zip explicitly. The service
//! flashes whatever file it is given; this command only makes sure the path is
//! usable *before* anything is queued and says exactly what will be flashed.
//! No version is ever compared: a force-install is the user's decision, and the
//! service replays it verbatim.
//!
//! ```text
//! firmware status                     read firmware-update-status and the reported nRF version
//! firmware update                     scooter:bluetooth  firmware-update
//! firmware force-install <path>       scooter:bluetooth  firmware-update-file:<absolute path>
//! ```
//!
//! The pair naming below mirrors the service's private `split_pair_name` /
//! `pair_beside`; the service decides whether it flashes one zip or both
//! halves, so the CLI only reports it.

use std::path::{Path, PathBuf};

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use serde_json::json;

use crate::style::Style;
use crate::{raw_value, table, CliError, RenderCtx};

pub const HELP: &str = "firmware [status]\n\
firmware update\n\
firmware force-install <path>\n\
status         print the nRF firmware update status and reported version.\n\
update         flash the newest shipped zip pair unconditionally.\n\
force-install  flash one named .zip (or the pair it belongs to) through the serial\n\
               DFU tool. The path is validated here and resolved to an absolute\n\
               path; the service never compares versions. A missing, non-regular,\n\
               unreadable or non-.zip path is refused before anything is queued.";

const USAGE: &str =
    "usage: firmware [status]\n       firmware update\n       firmware force-install <path>";

/// The queue the bluetooth service consumes.
const QUEUE: &str = "scooter:bluetooth";

#[derive(Debug)]
struct Request {
    queue: String,
    command: String,
    summary: String,
}

pub fn run(c: &mut Client, args: &[String], ctx: RenderCtx) -> Result<String, CliError> {
    match args {
        [] => status(c, ctx),
        [one] if one == "status" => status(c, ctx),
        [one] if one == "update" => update(c, ctx.style),
        [verb, tail @ ..] if verb == "force-install" => force_install(c, tail, ctx.style),
        _ => Err(CliError::Usage(USAGE.to_string())),
    }
}

fn status(c: &mut Client, ctx: RenderCtx) -> Result<String, CliError> {
    let ble = c
        .state_get(StateKey::Ble)
        .map_err(|e| CliError::Runtime(format!("ble: {e}")))?;
    let system = c
        .state_get(StateKey::System)
        .map_err(|e| CliError::Runtime(format!("system: {e}")))?;
    let nrf_ver = raw_value(&system, "nrf-fw-version");
    let update_status = raw_value(&ble, "firmware-update-status");

    if ctx.json {
        return crate::pretty_json(&json!({
            "nrf_version": nrf_ver,
            "update_status": update_status,
        }));
    }

    let style = ctx.style;
    Ok(table::section(
        style,
        "Firmware",
        None,
        &[
            (
                "nRF version",
                nrf_ver
                    .as_deref()
                    .map(|v| style.bold(v))
                    .unwrap_or_else(|| style.missing()),
            ),
            (
                "Update status",
                update_status
                    .as_deref()
                    .map(|v| style.status(v))
                    .unwrap_or_else(|| style.missing()),
            ),
        ],
    ))
}

fn update(c: &mut Client, style: Style) -> Result<String, CliError> {
    let request = update_request(style);
    c.queue_send(&request.queue, request.command.as_bytes())?;
    Ok(request.summary)
}

fn force_install(c: &mut Client, args: &[String], style: Style) -> Result<String, CliError> {
    let request = force_request(only_path(args)?, style)?;
    c.queue_send(&request.queue, request.command.as_bytes())?;
    Ok(request.summary)
}

/// Exactly one `<path>`; anything else is a usage error.
fn only_path(args: &[String]) -> Result<&str, CliError> {
    match args {
        [path] => Ok(path),
        _ => Err(CliError::Usage(format!(
            "{USAGE}\nexactly one <path> is expected"
        ))),
    }
}

fn update_request(style: Style) -> Request {
    Request {
        queue: QUEUE.to_string(),
        command: "firmware-update".to_string(),
        summary: table::section(
            style,
            "Firmware Update Queued",
            None,
            &[
                ("Queue", style.bold(QUEUE)),
                ("Payload", "firmware-update".to_string()),
                (
                    "Flash",
                    "newest shipped zip pair, unconditional (no version comparison)".to_string(),
                ),
            ],
        ),
    }
}

/// Validate the named file and build the payload. Everything that can be
/// checked without the bus is checked here, so a typo is a refusal, not a
/// failed DFU run.
fn force_request(arg: &str, style: Style) -> Result<Request, CliError> {
    if arg.trim().is_empty() {
        return Err(CliError::Usage(format!(
            "{USAGE}\n<path> must not be empty"
        )));
    }
    let path = Path::new(arg);
    let meta = std::fs::metadata(path)
        .map_err(|e| CliError::Runtime(format!("no such file: {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(CliError::Runtime(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    if !arg.ends_with(".zip") {
        return Err(CliError::Runtime(format!(
            "unsupported file type: {} (expected .zip)",
            path.display()
        )));
    }
    std::fs::File::open(path)
        .map_err(|e| CliError::Runtime(format!("cannot read {}: {e}", path.display())))?;
    let absolute = std::fs::canonicalize(path)
        .map_err(|e| CliError::Runtime(format!("cannot resolve {}: {e}", path.display())))?;

    let mut rows = vec![
        ("Queue", style.bold(QUEUE)),
        (
            "Payload",
            format!("firmware-update-file:{}", absolute.display()),
        ),
    ];
    match pair_beside(&absolute) {
        Some((bl, app)) => rows.push((
            "Flash",
            format!(
                "pair: {} and {} (both halves are flashed)",
                bl.display(),
                app.display()
            ),
        )),
        None => rows.push((
            "Flash",
            "single zip, flashed as-is (no version comparison)".to_string(),
        )),
    }
    Ok(Request {
        queue: QUEUE.to_string(),
        command: format!("firmware-update-file:{}", absolute.display()),
        summary: table::section(style, "Firmware Force-Install Accepted", None, &rows),
    })
}

/// The pair the service would flash for this path: both halves must be on
/// disk, exactly as `firmware_update::pair_beside` decides it.
fn pair_beside(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let name = path.file_name()?.to_string_lossy();
    let (prefix, version) = split_pair_name(&name)?;
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    let bl = dir.join(format!("{prefix}-bl-{version}.zip"));
    let app = dir.join(format!("{prefix}-app-{version}.zip"));
    (bl.is_file() && app.is_file()).then_some((bl, app))
}

/// `<prefix>-(bl|app)-<version>.zip` → `(prefix, version)`, taking the
/// rightmost separator whose tail is a `v…` version. Mirrors
/// `firmware_update::split_pair_name`; the service's copy stays authoritative.
fn split_pair_name(name: &str) -> Option<(String, String)> {
    let stem = name.strip_suffix(".zip")?;
    let mut best: Option<(usize, &str)> = None;
    for sep in ["-bl-", "-app-"] {
        let mut from = 0;
        while let Some(rel) = stem[from..].find(sep) {
            let idx = from + rel;
            let version = &stem[idx + sep.len()..];
            if idx > 0
                && version.len() > 1
                && version.starts_with('v')
                && best.is_none_or(|(b, _)| idx > b)
            {
                best = Some((idx, version));
            }
            from = idx + 1;
        }
    }
    best.map(|(idx, version)| (stem[..idx].to_string(), version.to_string()))
}

#[cfg(test)]
#[path = "../tests/unit/firmware.rs"]
mod tests;
