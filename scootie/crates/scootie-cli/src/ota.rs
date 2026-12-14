//! `scootie-cli ota install <source>` — install one release from a
//! caller-specified source.
//!
//! `<source>` is a local path, a `file://` URL or an `http(s)://` URL to a
//! `.zck` or `.swu`; it may carry a `#sha256=` or `:sha256:` digest suffix. The
//! command validates what it can see without a bus round trip — readability,
//! file type, the `.swu` a `.zck` pairs with, the publisher's board/tag naming
//! and the digest's shape — then queues the update service's command:
//!
//! ```text
//! ota-install:<source>            (a .swu, or a .zck whose sibling .swu exists)
//! ota-install:<source>\n<swu>     (--swu names the delta .swu explicitly)
//! ```
//!
//! The service re-checks every fact. A **local** digest is also compared here,
//! before anything is queued; a remote digest can only be shape-checked until
//! the bytes are fetched, and the service compares that one after the download.
//!
//! The naming helpers here mirror `scootie-update`'s `asset_identity`/
//! `sibling_swu`. The CLI deliberately does not depend on that crate (it would
//! pull the HTTP/range stack into a bus client), so the two copies must stay in
//! step; the service's copy is authoritative.

use std::path::Path;

use scootie_bus::args::{Arg, Parser};
use scootie_bus::client::Client;

use crate::style::Style;
use crate::{table, CliError};

pub const HELP: &str = "ota check [--component mdb|dbc|all]\n\
ota install <source> [--component mdb|dbc] [--swu PATH]\n\
check    Trigger an immediate update check (default: mdb orchestrates dbc).\n\
         --component dbc queues the DBC directly (the DBC must be powered on).\n\
install  Install one release. <source> is a local path, a file:// URL or an http(s):// URL:\n\
  .zck         served in place through the update service's loopback range server;\n\
               the delta .swu beside it (or --swu PATH) is installed\n\
  .swu         installed as published; a .zck beside it makes it a delta\n\
  http(s) .swu the existing online path (index/digest checks)\n\
A #sha256=<hex> suffix names the digest the service must verify.";

const USAGE: &str = "usage: ota install <source> [--component mdb|dbc] [--swu PATH]";
const CHECK_USAGE: &str = "usage: ota check [--component mdb|dbc|all]";

#[derive(Debug)]
struct Request {
    /// `scooter:update:<component>`.
    queue: String,
    /// The service's command payload.
    command: String,
    /// What the user sees on acceptance.
    summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckTarget {
    All,
    Mdb,
    Dbc,
}

pub fn check(c: &mut Client, args: &[String], style: Style) -> Result<String, CliError> {
    let target = parse_check(args)?;
    let (queue, label) = match target {
        CheckTarget::All => ("scooter:update:mdb", "mdb, dbc (orchestrated by mdb)"),
        CheckTarget::Mdb => ("scooter:update:mdb", "mdb"),
        CheckTarget::Dbc => ("scooter:update:dbc", "dbc"),
    };
    c.queue_send(queue, b"check-now")?;
    Ok(table::section(
        style,
        "OTA Check Queued",
        None,
        &[
            ("Components", style.bold(label)),
            ("Queue", queue.to_string()),
            ("Command", "check-now".to_string()),
        ],
    ))
}

fn parse_check(args: &[String]) -> Result<CheckTarget, CliError> {
    let mut component: Option<String> = None;
    let mut parser = Parser::new(args);
    while let Some(arg) = parser
        .next_arg()
        .map_err(|e| CliError::Usage(format!("{CHECK_USAGE}\n{e}")))?
    {
        match arg {
            Arg::Flag(flag) => match flag.as_ref() {
                "--component" => {
                    component = Some(
                        parser
                            .take_value("--component")
                            .map_err(|_| CliError::Usage(CHECK_USAGE.to_string()))?,
                    );
                }
                other => {
                    let _ = parser.unknown_flag(other);
                    return Err(CliError::Usage(format!(
                        "{CHECK_USAGE}\nunexpected argument: {other}"
                    )));
                }
            },
            Arg::Positional(other) => {
                return Err(CliError::Usage(format!(
                    "{CHECK_USAGE}\nunexpected argument: {other}"
                )));
            }
        }
    }
    match component.as_deref() {
        None | Some("all") => Ok(CheckTarget::All),
        Some("mdb") => Ok(CheckTarget::Mdb),
        Some("dbc") => Ok(CheckTarget::Dbc),
        Some(_) => Err(CliError::Usage(format!(
            "{CHECK_USAGE}\n--component must be mdb, dbc or all"
        ))),
    }
}

pub fn install(c: &mut Client, args: &[String], style: Style) -> Result<String, CliError> {
    let request = parse(args, style)?;
    c.queue_send(&request.queue, request.command.as_bytes())?;
    Ok(request.summary)
}

fn parse(args: &[String], style: Style) -> Result<Request, CliError> {
    let mut component: Option<String> = None;
    let mut swu: Option<String> = None;
    let mut source: Option<String> = None;
    let mut parser = Parser::new(args);
    while let Some(arg) = parser
        .next_arg()
        .map_err(|e| CliError::Usage(format!("{USAGE}\n{e}")))?
    {
        match arg {
            Arg::Flag(flag) => match flag.as_ref() {
                "--component" => {
                    component = Some(
                        parser
                            .take_value("--component")
                            .map_err(|_| CliError::Usage(USAGE.to_string()))?,
                    );
                }
                "--swu" => {
                    swu = Some(
                        parser
                            .take_value("--swu")
                            .map_err(|_| CliError::Usage(USAGE.to_string()))?,
                    );
                }
                other => {
                    let _ = parser.unknown_flag(other);
                    return Err(CliError::Usage(format!("{USAGE}\nunknown option: {other}")));
                }
            },
            Arg::Positional(value) => {
                if source.replace(value.to_string()).is_some() {
                    return Err(CliError::Usage(format!(
                        "{USAGE}\nexactly one <source> is expected"
                    )));
                }
            }
        }
    }
    let Some(source) = source else {
        return Err(CliError::Usage(USAGE.to_string()));
    };
    let (raw, checksum) = split_digest(&source);
    if let Some(checksum) = &checksum {
        check_digest_shape(checksum)?;
    }
    let identity_from_source = asset_identity(&raw);
    let identity_from_swu = swu.as_deref().and_then(asset_identity);
    let component = match component {
        Some(explicit) => {
            if !matches!(explicit.as_str(), "mdb" | "dbc") {
                return Err(CliError::Usage(format!(
                    "{USAGE}\n--component must be mdb or dbc"
                )));
            }
            explicit
        }
        None => identity_from_source
            .as_ref()
            .or(identity_from_swu.as_ref())
            .map(|(board, _)| board.clone())
            .unwrap_or_else(|| "mdb".to_string()),
    };

    // An http(s) source is the existing online path, which installs a `.swu`.
    if raw.starts_with("http://") || raw.starts_with("https://") {
        if swu.is_some() {
            return Err(CliError::Usage(format!(
                "{USAGE}\n--swu is only used with a local .zck"
            )));
        }
        if !raw.ends_with(".swu") {
            return Err(CliError::Runtime(format!(
                "unsupported file type: {raw} (a remote source must be a .swu; \
                 a .zck is served from a local file)"
            )));
        }
        if let Some((board, _)) = &identity_from_source {
            if board != &component {
                return Err(CliError::Runtime(format!(
                    "board mismatch: {raw} is a {board} asset, --component is {component}"
                )));
            }
        }
        return Ok(Request {
            queue: format!("scooter:update:{component}"),
            command: format!("ota-install:{source}"),
            summary: accepted(&component, &raw, style),
        });
    }

    let path = local_path(&raw);
    let file = Path::new(&path);
    std::fs::File::open(file)
        .map_err(|e| CliError::Runtime(format!("cannot read {}: {e}", file.display())))?;
    let is_zck = path.ends_with(".zck");
    let is_swu = path.ends_with(".swu");
    if !is_zck && !is_swu {
        return Err(CliError::Runtime(format!(
            "unsupported file type: {} (expected .zck or .swu)",
            file.display()
        )));
    }
    let identity = asset_identity(&path);
    if let Some((board, _)) = &identity {
        if board != &component {
            return Err(CliError::Runtime(format!(
                "board mismatch: {} is a {board} asset, --component is {component}",
                file.display()
            )));
        }
    }
    // A local digest is compared here, before anything is queued: the file is
    // right there, so a mismatch is the user's typo, not an install outcome.
    // A remote digest can only be shape-checked until the bytes are fetched;
    // the service compares that one after the download.
    if let Some(expected) = &checksum {
        verify_local_digest(file, expected)?;
    }

    let mut command = format!("ota-install:{source}");
    if is_zck {
        let swu_path = match &swu {
            Some(explicit) => {
                if !explicit.ends_with(".swu") {
                    return Err(CliError::Runtime(format!(
                        "--swu must name a .swu file: {explicit}"
                    )));
                }
                explicit.clone()
            }
            None => match sibling_swu(&path) {
                Some(candidate) => candidate,
                None => {
                    return Err(CliError::Runtime(format!(
                        "no staged .swu for {}: stage the delta .swu beside it or pass --swu PATH",
                        file.display()
                    )));
                }
            },
        };
        if !Path::new(&swu_path).is_file() {
            return Err(CliError::Runtime(format!(
                "no staged .swu for {}: {swu_path} is not there; pass --swu PATH",
                file.display()
            )));
        }
        // Board and tag must be resolvable here: the service refuses a `.zck`
        // it cannot attribute to a board and release, so the CLI says so now.
        // A differently named `.zck` takes the identity from the `.swu` it
        // pairs with (which is the file the service installs).
        let identity = identity.or_else(|| asset_identity(&swu_path));
        let Some((board, tag)) = identity else {
            return Err(CliError::Runtime(format!(
                "cannot resolve the board/tag of {}: expected scootie-<board>-<tag>.img.zck, \
                 or pass --swu naming one",
                file.display()
            )));
        };
        if board != component {
            return Err(CliError::Runtime(format!(
                "board mismatch: {} is a {board} asset, --component is {component}",
                file.display()
            )));
        }
        if let Some((_, swu_tag)) = asset_identity(&swu_path) {
            if swu_tag != tag {
                return Err(CliError::Runtime(format!(
                    "tag mismatch: {} carries tag {tag}, {swu_path} carries tag {swu_tag}",
                    file.display()
                )));
            }
        }
        if swu.is_some() {
            command.push('\n');
            command.push_str(&swu_path);
        }
    } else if let Some(explicit) = &swu {
        if Path::new(explicit) != file {
            return Err(CliError::Usage(format!(
                "{USAGE}\n--swu is only used to pair a .zck with its .swu"
            )));
        }
    }

    Ok(Request {
        queue: format!("scooter:update:{component}"),
        command,
        summary: accepted(&component, &format!("{}", file.display()), style),
    })
}

/// What the user sees once the command is queued, laid out as a titled block.
fn accepted(component: &str, source: &str, style: Style) -> String {
    table::section(
        style,
        "OTA Install Accepted",
        None,
        &[
            ("Component", style.bold(component)),
            ("Source", source.to_string()),
        ],
    )
}

/// `src[#sha256=<hex>|:sha256:<hex>]` → `(src, Some("sha256:<hex>"))`.
fn split_digest(source: &str) -> (String, Option<String>) {
    for marker in ["#sha256=", ":sha256:"] {
        if let Some(at) = source.find(marker) {
            let digest = &source[at + marker.len()..];
            return (source[..at].to_string(), Some(format!("sha256:{digest}")));
        }
    }
    (source.to_string(), None)
}

/// A digest is verified by the service; the CLI only rejects a malformed one.
fn check_digest_shape(checksum: &str) -> Result<(), CliError> {
    let hex = checksum.trim_start_matches("sha256:");
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CliError::Runtime(format!(
            "invalid digest: expected 64 hex characters, got {hex:?}"
        )));
    }
    Ok(())
}

/// Compare a local file against its declared digest, before anything is
/// queued. A remote source's digest cannot be compared here (`ota install
/// <url>#sha256=…` says so and leaves the comparison to the service after the
/// download).
fn verify_local_digest(file: &Path, expected: &str) -> Result<(), CliError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut handle = std::fs::File::open(file)
        .map_err(|e| CliError::Runtime(format!("cannot read {}: {e}", file.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match handle.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(CliError::Runtime(format!(
                    "cannot read {}: {e}",
                    file.display()
                )));
            }
        }
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let expected = expected.trim_start_matches("sha256:").to_ascii_lowercase();
    if actual != expected {
        return Err(CliError::Runtime(format!(
            "digest mismatch: {} is sha256:{actual}, not sha256:{expected}",
            file.display()
        )));
    }
    Ok(())
}

/// `file://` URL → the local path it names (`file:///x`, `file://localhost/x`).
fn local_path(source: &str) -> String {
    let Some(rest) = source.strip_prefix("file://") else {
        return source.to_string();
    };
    rest.strip_prefix("localhost").unwrap_or(rest).to_string()
}

/// `scootie-<board>-<tag>.{img.zck,swu,full.swu}` → `(board, tag)`.
fn asset_identity(path: &str) -> Option<(String, String)> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".full.swu"))
        .or_else(|| name.strip_suffix(".swu"))
        .or_else(|| name.strip_suffix(".zck"))?;
    let rest = stem.strip_prefix("scootie-")?;
    let (board, tag) = rest.split_once('-')?;
    if !matches!(board, "mdb" | "dbc") || tag.is_empty() {
        return None;
    }
    Some((board.to_string(), tag.to_string()))
}

/// The delta `.swu` beside a `.zck` (`x.img.zck` → `x.swu`).
fn sibling_swu(zck: &str) -> Option<String> {
    let name = zck.rsplit('/').next().unwrap_or(zck);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".zck"))?;
    let dir = &zck[..zck.len() - name.len()];
    Some(format!("{dir}{stem}.swu"))
}

#[cfg(test)]
#[path = "../tests/unit/ota.rs"]
mod tests;
