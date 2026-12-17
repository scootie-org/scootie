//! CLI parsing and applet entry point for `scootie-mapstore`.

use std::path::PathBuf;

use crate::service::MapService;
use crate::store::{InstallOutcome, Store, DEFAULT_ACTIVE_ROOT};

pub const USAGE: &str = "\
scootie-mapstore — device map store and range update engine

USAGE:
  scootie-mapstore install <FILE.scootiemap> [--active DIR]
  scootie-mapstore verify <FILE.scootiemap>
  scootie-mapstore update --target <PATH|URL> [--active DIR]
  scootie-mapstore status [--active DIR]
  scootie-mapstore rollback [--active DIR]
  scootie-mapstore service [--socket PATH] [--active DIR]
  scootie-mapstore --help

OPTIONS:
  --active DIR     Active map directory (default /data/maps/active)
  --target SRC     Target .scootiemap path or http(s) URL
  --socket PATH    Bus socket for service (default /run/scootie/bus.sock)
  -h, --help       Show this help
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Install { file: PathBuf },
    Verify { file: PathBuf },
    Update { target: String },
    Status,
    Rollback,
    Service,
    Help,
}

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    command: Command,
    active: PathBuf,
    socket: Option<PathBuf>,
}

fn parse_cli(args: &[String]) -> std::result::Result<Cli, String> {
    let mut command_name: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut active: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut help = false;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v.to_string())));
        let mut take_value = |name: &str| -> std::result::Result<String, String> {
            if let Some(v) = inline.clone() {
                Ok(v)
            } else {
                iter.next()
                    .cloned()
                    .ok_or_else(|| format!("{name} requires a value"))
            }
        };
        match flag {
            "-h" | "--help" | "help" => help = true,
            "--active" => active = Some(PathBuf::from(take_value("--active")?)),
            "--socket" => socket = Some(PathBuf::from(take_value("--socket")?)),
            "--target" => target = Some(take_value("--target")?),
            "--log-level" | "--log" | "-l" => {
                let _ = take_value(flag)?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}"));
            }
            other => {
                if command_name.is_none() {
                    command_name = Some(other.to_string());
                } else {
                    positional.push(other.to_string());
                }
            }
        }
    }
    if help {
        return Ok(Cli {
            command: Command::Help,
            active: active.unwrap_or_else(|| PathBuf::from(DEFAULT_ACTIVE_ROOT)),
            socket,
        });
    }
    let name = command_name.ok_or_else(|| "missing command".to_string())?;
    let command = match name.as_str() {
        "install" => {
            if positional.len() != 1 {
                return Err("install requires exactly one <FILE.scootiemap>".to_string());
            }
            if target.is_some() {
                return Err("install does not accept --target".to_string());
            }
            Command::Install {
                file: PathBuf::from(positional.remove(0)),
            }
        }
        "verify" => {
            if positional.len() != 1 {
                return Err("verify requires exactly one <FILE.scootiemap>".to_string());
            }
            if target.is_some() {
                return Err("verify does not accept --target".to_string());
            }
            Command::Verify {
                file: PathBuf::from(positional.remove(0)),
            }
        }
        "update" => {
            if !positional.is_empty() {
                return Err(format!("unexpected argument {}", positional[0]));
            }
            let target = target.ok_or_else(|| "update requires --target <PATH|URL>".to_string())?;
            Command::Update { target }
        }
        "status" => {
            if target.is_some() || !positional.is_empty() {
                return Err("status takes no positional arguments or --target".to_string());
            }
            Command::Status
        }
        "rollback" => {
            if target.is_some() || !positional.is_empty() {
                return Err("rollback takes no positional arguments or --target".to_string());
            }
            Command::Rollback
        }
        "service" => {
            if target.is_some() || !positional.is_empty() {
                return Err("service takes no positional arguments or --target".to_string());
            }
            Command::Service
        }
        other => return Err(format!("unknown command {other}")),
    };
    if socket.is_some() && !matches!(command, Command::Service) {
        return Err("--socket is only valid for service".to_string());
    }
    Ok(Cli {
        command,
        active: active.unwrap_or_else(|| PathBuf::from(DEFAULT_ACTIVE_ROOT)),
        socket,
    })
}

fn print_install(outcome: &InstallOutcome) {
    if outcome.up_to_date {
        println!(
            "up-to-date region={} version={} root={} slot={}",
            outcome.region, outcome.version, outcome.root_hex, outcome.slot
        );
    } else {
        println!(
            "installed region={} version={} root={} slot={} previous={}",
            outcome.region,
            outcome.version,
            outcome.root_hex,
            outcome.slot,
            outcome.previous.as_deref().unwrap_or("-")
        );
    }
}

/// Run the mapstore applet. `args` is the full argv (`args[0]` is the applet
/// name); logging is initialized by the caller.
pub fn run(args: Vec<String>) -> i32 {
    let normalized: Vec<String> = match args.first() {
        Some(first)
            if !first.starts_with('-')
                && !matches!(
                    first.as_str(),
                    "install" | "verify" | "update" | "status" | "rollback" | "service" | "help"
                )
                && args.len() > 1 =>
        {
            args.iter().skip(1).cloned().collect()
        }
        _ => args.clone(),
    };
    let cli = match parse_cli(&normalized) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("scootie-mapstore: {err}\n\n{USAGE}");
            return 2;
        }
    };
    match cli.command {
        Command::Help => {
            println!("{USAGE}");
            0
        }
        Command::Install { file } => {
            let store = Store::new(&cli.active);
            match store.install(&file) {
                Ok(outcome) => {
                    print_install(&outcome);
                    log::info!(
                        "mapstore install {}: root={} version={} slot={}",
                        file.display(),
                        outcome.root_hex,
                        outcome.version,
                        outcome.slot
                    );
                    0
                }
                Err(err) => {
                    eprintln!("scootie-mapstore: {err}");
                    log::error!("mapstore install failed: {err}");
                    1
                }
            }
        }
        Command::Verify { file } => match Store::verify_container(&file) {
            Ok(summary) => {
                let header = match scootie_router_format::scootiemap::read_header_from_file(&file) {
                    Ok(header) => header,
                    Err(err) => {
                        eprintln!("scootie-mapstore: {err}");
                        return 1;
                    }
                };
                println!(
                    "ok region={} version={} root={} bytes={} tiles={} router_chunks={} geocoder_chunks={}",
                    header.region,
                    header.version,
                    scootie_router_format::hex(&summary.root),
                    summary.file_len,
                    summary.tiles_count,
                    summary.router_chunks_count,
                    summary.geocoder_chunks_count
                );
                0
            }
            Err(err) => {
                eprintln!("scootie-mapstore: {err}");
                log::error!("mapstore verify failed: {err}");
                1
            }
        },
        Command::Update { target } => {
            let store = Store::new(&cli.active);
            match store.update(&target) {
                Ok(stats) => {
                    if stats.up_to_date {
                        println!(
                            "up-to-date version={} root={}",
                            stats.target_version, stats.target_root
                        );
                    } else {
                        println!(
                            "updated version={} root={} slot={} changed_buckets={} tiles_changed={} tiles_added={} tiles_removed={} router_chunks_reused={} router_chunks_fetched={} geocoder_chunks_reused={} geocoder_chunks_fetched={} fetched_bytes={} reused_bytes={}",
                            stats.target_version,
                            stats.target_root,
                            stats.slot,
                            stats.changed_buckets,
                            stats.tiles_changed,
                            stats.tiles_added,
                            stats.tiles_removed,
                            stats.router_chunks_reused,
                            stats.router_chunks_fetched,
                            stats.geocoder_chunks_reused,
                            stats.geocoder_chunks_fetched,
                            stats.fetched_bytes,
                            stats.reused_bytes
                        );
                    }
                    0
                }
                Err(err) => {
                    eprintln!("scootie-mapstore: {err}");
                    log::error!("mapstore update failed: {err}");
                    1
                }
            }
        }
        Command::Status => {
            let store = Store::new(&cli.active);
            match store.status() {
                Ok(Some(status)) => {
                    println!(
                        "active={} slot={} region={} version={} root={}",
                        status.slot, status.slot, status.region, status.version, status.root
                    );
                    0
                }
                Ok(None) => {
                    eprintln!(
                        "scootie-mapstore: no active map in {}",
                        cli.active.display()
                    );
                    1
                }
                Err(err) => {
                    eprintln!("scootie-mapstore: {err}");
                    1
                }
            }
        }
        Command::Rollback => {
            let store = Store::new(&cli.active);
            match store.rollback() {
                Ok(outcome) => {
                    println!(
                        "rolled-back active={} previous={} version={} root={}",
                        outcome.slot, outcome.previous_slot, outcome.version, outcome.root
                    );
                    0
                }
                Err(err) => {
                    eprintln!("scootie-mapstore: {err}");
                    log::error!("mapstore rollback failed: {err}");
                    1
                }
            }
        }
        Command::Service => {
            let socket = cli
                .socket
                .unwrap_or_else(|| PathBuf::from(scootie_bus::DEFAULT_SOCKET));
            match MapService::connect(&socket, &cli.active) {
                Ok(mut service) => {
                    log::info!(
                        "mapstore service listening on {} for active {}",
                        socket.display(),
                        cli.active.display()
                    );
                    match service.run_forever() {
                        Ok(()) => 0,
                        Err(err) => {
                            eprintln!("scootie-mapstore: {err}");
                            log::error!("mapstore service failed: {err}");
                            1
                        }
                    }
                }
                Err(err) => {
                    eprintln!("scootie-mapstore: {err}");
                    log::error!("mapstore service connect failed: {err}");
                    1
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_subcommands_and_defaults() {
        let cli = parse_cli(&args(&["install", "a.scootiemap"])).unwrap();
        assert_eq!(
            cli.command,
            Command::Install {
                file: PathBuf::from("a.scootiemap")
            }
        );
        assert_eq!(cli.active, PathBuf::from(DEFAULT_ACTIVE_ROOT));

        let cli = parse_cli(&args(&[
            "update",
            "--target",
            "http://x/map",
            "--active",
            "/tmp/a",
        ]))
        .unwrap();
        assert_eq!(
            cli.command,
            Command::Update {
                target: "http://x/map".to_string()
            }
        );
        assert_eq!(cli.active, PathBuf::from("/tmp/a"));

        let cli = parse_cli(&args(&["status", "--active=/tmp/b"])).unwrap();
        assert_eq!(cli.command, Command::Status);
        assert_eq!(cli.active, PathBuf::from("/tmp/b"));
    }

    #[test]
    fn parses_service_socket_option() {
        let cli = parse_cli(&args(&[
            "service",
            "--socket",
            "/tmp/bus.sock",
            "--active",
            "/tmp/maps",
        ]))
        .unwrap();
        assert_eq!(cli.command, Command::Service);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/bus.sock")));
        assert_eq!(cli.active, PathBuf::from("/tmp/maps"));
        assert!(parse_cli(&args(&["install", "a", "--socket", "/tmp/bus"])).is_err());
    }

    #[test]
    fn rejects_missing_arguments() {
        assert!(parse_cli(&args(&[])).is_err());
        assert!(parse_cli(&args(&["install"])).is_err());
        assert!(parse_cli(&args(&["verify", "a", "b"])).is_err());
        assert!(parse_cli(&args(&["update"])).is_err());
        assert!(parse_cli(&args(&["nope"])).is_err());
    }

    #[test]
    fn help_is_success() {
        assert_eq!(run(args(&["scootie-mapstore", "--help"])), 0);
        assert_eq!(run(args(&["--help"])), 0);
    }
}
