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

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::table;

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

pub fn run(c: &mut Client, args: &[String]) -> Result<String, String> {
    match args {
        [] => status(c),
        [one] if one == "status" => status(c),
        [one] if one == "update" => update(c),
        [verb, tail @ ..] if verb == "force-install" => force_install(c, tail),
        _ => Err(USAGE.to_string()),
    }
}

fn status(c: &mut Client) -> Result<String, String> {
    let ble = c
        .state_get(StateKey::Ble)
        .map_err(|e| format!("ble: {e}"))?;
    let system = c
        .state_get(StateKey::System)
        .map_err(|e| format!("system: {e}"))?;
    Ok(table::section(
        "Firmware",
        "",
        &[
            ("nRF version", value(&system, "nrf-fw-version")),
            ("update status", value(&ble, "firmware-update-status")),
        ],
    ))
}

fn update(c: &mut Client) -> Result<String, String> {
    let request = update_request();
    c.queue_send(&request.queue, request.command.as_bytes())?;
    Ok(request.summary)
}

fn force_install(c: &mut Client, args: &[String]) -> Result<String, String> {
    let request = force_request(only_path(args)?)?;
    c.queue_send(&request.queue, request.command.as_bytes())?;
    Ok(request.summary)
}

/// Exactly one `<path>`; anything else is a usage error.
fn only_path(args: &[String]) -> Result<&str, String> {
    match args {
        [path] => Ok(path),
        _ => Err(format!("{USAGE}\nexactly one <path> is expected")),
    }
}

fn update_request() -> Request {
    Request {
        queue: QUEUE.to_string(),
        command: "firmware-update".to_string(),
        summary: table::section(
            "firmware update queued",
            "",
            &[
                ("queue", QUEUE.to_string()),
                ("payload", "firmware-update".to_string()),
                (
                    "flash",
                    "newest shipped zip pair, unconditional (no version comparison)".to_string(),
                ),
            ],
        ),
    }
}

/// Validate the named file and build the payload. Everything that can be
/// checked without the bus is checked here, so a typo is a refusal, not a
/// failed DFU run.
fn force_request(arg: &str) -> Result<Request, String> {
    if arg.trim().is_empty() {
        return Err(format!("{USAGE}\n<path> must not be empty"));
    }
    let path = Path::new(arg);
    let meta =
        std::fs::metadata(path).map_err(|e| format!("no such file: {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if !arg.ends_with(".zip") {
        return Err(format!(
            "unsupported file type: {} (expected .zip)",
            path.display()
        ));
    }
    std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let absolute = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;

    let mut rows = vec![
        ("queue", QUEUE.to_string()),
        (
            "payload",
            format!("firmware-update-file:{}", absolute.display()),
        ),
    ];
    match pair_beside(&absolute) {
        Some((bl, app)) => rows.push((
            "flash",
            format!(
                "pair: {} and {} (both halves are flashed)",
                bl.display(),
                app.display()
            ),
        )),
        None => rows.push((
            "flash",
            "single zip, flashed as-is (no version comparison)".to_string(),
        )),
    }
    Ok(Request {
        queue: QUEUE.to_string(),
        command: format!("firmware-update-file:{}", absolute.display()),
        summary: table::section("firmware force-install accepted", "", &rows),
    })
}

fn value(h: &scootie_bus::broker::Hash, name: &str) -> String {
    match h.get(name) {
        Some(Val::Text(v)) if !v.is_empty() => v.clone(),
        Some(Val::Int(v)) => v.to_string(),
        Some(Val::Float(v)) => v.to_string(),
        Some(Val::Bool(v)) => v.to_string(),
        _ => "unknown".into(),
    }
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
