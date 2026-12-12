//! `scootie-cli` — the bus CLI client. It shows live vehicle state:
//! `scootie-cli get vehicle`, `scootie-cli watch vehicle`, `scootie-cli status`.

mod button;
mod firmware;
mod operational;
mod ota;
mod table;

use std::path::PathBuf;
use std::process::exit;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{socket_arg, state_key_from_wire, state_key_wire, BusError, DEFAULT_SOCKET};

fn help(group: &str) -> &'static str {
    match group {
        "button" => button::HELP,
        "battery" | "batteries" => "battery [status] [0|1|aux|cb ...]\nShow charge, electrical measurements and reported pack faults.",
        "vehicle" => "vehicle [status|lock|unlock|open]\nControls queue guarded requests; use status to check the outcome.",
        "modem" => "modem [status|enable|disable]\nmodem apn [get]\nmodem apn set <APN>\nUse an empty quoted APN to clear the override. Saved settings are applied asynchronously.\nEnable/disable queue requests; check modem status for the outcome.",
        "settings" => "settings [list]\nsettings get [KEY ...]\nsettings set <KEY> <VALUE>\nSingle-key get prints its value; get without keys retains the full listing.",
        "gps" => "gps [status]\nShow receiver state, fix, satellites and position when a fix exists.",
        "fault" | "faults" => "faults [GROUP ...]\nfault [list [GROUP ...]]\nfault raise <GROUP> <CODE>\nfault clear <GROUP> <CODE>\nLists currently reported faults; empty sets do not prove hardware health.",
        "diag" => "diag battery [0|1|aux|cb ...]\ndiag version\ndiag modem\ndiag gps\ndiag faults [GROUP ...]",
        "version" => "version [status]\nShow board, component firmware and update versions.",
        "broker" => "broker [status]\nShow settings readiness and seeded field count.",
        "queue" => "queue send <QUEUE> <PAYLOAD>\nqueue recv <QUEUE> [WAIT_MS]",
        "ota" => ota::HELP,
        "firmware" => firmware::HELP,
        "overlay" => "overlay show <TITLE> [--body TEXT] [--caption TEXT] [--icon NAME] [--busy]\noverlay clear\nShow or clear a full-screen dashboard message overlay.",
        "rpc" => "rpc call <METHOD> [PAYLOAD]",
        "get" => "get <STATE_KEY>\nPrint a raw state hash. For a setting, use settings get <KEY>.",
        "push" | "seed" => "push <STATE_KEY> k=v [k=v ...]\nseed <STATE_KEY> k=v [k=v ...]",
        "watch" => "watch <STATE_KEY> [FIELD]\nPrint state changes until interrupted.",
        _ => "usage: scootie-cli [--socket PATH] <command>\n\n  status                       scooter, batteries, connectivity and faults\n  battery [status] [ID ...]     battery details (0, 1, aux, cb)\n  version                      board and component versions\n  lock | unlock | open          guarded vehicle/seatbox requests\n  vehicle [status|lock|unlock|open]\n  modem [status|enable|disable|apn]\n  gps [status]                  receiver and fix status\n  faults [GROUP ...]            currently reported faults\n  settings [list|get|set]       view or change validated settings\n  diag battery|version|modem|gps|faults\n\n  button ACTION BUTTON         inject bench brake input (button --help)\n  broker status                broker readiness\n  keys | get KEY | watch KEY [FIELD]\n  push KEY k=v ... | seed KEY k=v ...\n  fault raise|clear GROUP CODE\n  rpc call METHOD [PAYLOAD]\n  queue send QUEUE PAYLOAD | queue recv QUEUE [MS]\n  ota check [--component mdb|dbc|all]
  ota install <source> [--component mdb|dbc] [--swu PATH]\n  firmware [status] | firmware update | firmware force-install <path>\n  overlay show <TITLE> [--body TEXT] [--caption TEXT] [--icon NAME] [--busy]\n  overlay clear\n\nUse '<command> --help' or 'help <command>' for details.",
    }
}

fn usage() -> ! {
    eprintln!("{}", help(""));
    exit(2);
}

/// Consume a leading `--socket PATH`: `None` means the flag is absent, `Err`
/// that it had no value (the caller prints usage).
fn take_socket(args: &mut Vec<String>) -> Result<Option<PathBuf>, ()> {
    if args.first().map(String::as_str) != Some("--socket") {
        return Ok(None);
    }
    let path = PathBuf::from(socket_arg(args).ok_or(())?);
    args.drain(0..2);
    Ok(Some(path))
}

/// The applet entry point. `args` is the full argv: `args[0]` is
/// `scootie-cli`; everything after it is the command line.
pub fn applet_main(args: Vec<String>) -> i32 {
    match run(args) {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(e) => {
            eprintln!("scootie-cli: {e}");
            1
        }
    }
}

/// The applet body, without process exits (usage still exits 2), so a harness
/// can drive the shipped CLI in-process.
fn run(args: Vec<String>) -> Result<String, String> {
    let mut socket = PathBuf::from(DEFAULT_SOCKET);
    let mut args: Vec<String> = args.into_iter().skip(1).collect();
    if let Some(path) = take_socket(&mut args).unwrap_or_else(|()| usage()) {
        socket = path;
    }
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        return Ok(help(args.get(1).map(String::as_str).unwrap_or("")).to_string());
    }
    if matches!(args.last().map(String::as_str), Some("--help" | "-h"))
        || (args.len() == 2 && args[1] == "help")
    {
        return Ok(help(&args[0]).to_string());
    }
    if args == ["keys"] {
        return Ok(registry());
    }
    let mut c =
        Client::connect(&socket).map_err(|e| format!("connect {}: {e}", socket.display()))?;
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let out = match cmd {
        "button" => button::run(&mut c, rest),
        "batteries" | "battery" => operational::batteries(&mut c, rest),
        "version" => operational::version(&mut c, rest),
        "vehicle" => operational::vehicle(&mut c, rest),
        "modem" => operational::modem(&mut c, rest),
        "lock" | "unlock" | "open" if rest.is_empty() => operational::command(&mut c, cmd),
        "diag" => match rest.first().map(String::as_str) {
            Some("battery") => operational::batteries(&mut c, &rest[1..]),
            Some("version") => operational::version(&mut c, &rest[1..]),
            Some("modem") => operational::modem(&mut c, &rest[1..]),
            Some("gps") => operational::gps(&mut c, &rest[1..]),
            Some("faults") => operational::faults(&mut c, &rest[1..]),
            _ => usage(),
        },
        "status" if rest.is_empty() => operational::status(&mut c),
        "gps" => operational::gps(&mut c, rest),
        "faults" => operational::faults(&mut c, rest),
        "broker" if rest.is_empty() || rest == ["status"] => c
            .status()
            .map(|(ready, n)| format!("settings-ready={ready} seeded-fields={n}"))
            .map_err(String::from),
        "get" => with_key(rest, |k| {
            c.state_get(k).map(|h| fmt_hash(&h)).map_err(String::from)
        }),
        "push" => with_key(rest, |k| {
            c.state_push(k, &parse_fields(&rest[1..])?)
                .map(|ch| {
                    if ch.is_empty() {
                        "no change".to_string()
                    } else {
                        ch.join(" ")
                    }
                })
                .map_err(String::from)
        }),
        "seed" => with_key(rest, |k| {
            c.seed_if_absent(k, &parse_fields(&rest[1..])?)
                .map(|s| {
                    if s.is_empty() {
                        "nothing seeded".to_string()
                    } else {
                        s.iter()
                            .map(|(n, v)| format!("{n}={}", fmt_val(v)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    }
                })
                .map_err(String::from)
        }),
        "watch" => with_key(rest, |k| {
            let field = rest.get(1).cloned().unwrap_or_default();
            c.state_subscribe(k, &field)?;
            loop {
                match c.next_notification() {
                    Ok(Notification::StateDelta { key, changed }) => {
                        println!(
                            "{key:?} {}",
                            changed
                                .iter()
                                .map(|(n, v)| format!("{n}={}", fmt_val(v)))
                                .collect::<Vec<_>>()
                                .join(" ")
                        );
                    }
                    Ok(_) => {}
                    Err(BusError::Idle) => continue,
                    Err(e) => return Err(e.to_string()),
                }
            }
        }),
        "fault" => match rest {
            [] => operational::faults(&mut c, &[]),
            [list, groups @ ..] if list == "list" => operational::faults(&mut c, groups),
            [verb, group, code] if matches!(verb.as_str(), "raise" | "clear") => {
                let changed = if verb == "raise" {
                    c.fault_raise(group, code, "")
                } else {
                    c.fault_clear(group, code)
                };
                changed
                    .map(|ch| if ch { "changed" } else { "unchanged" }.to_string())
                    .map_err(String::from)
            }
            _ => usage(),
        },
        "settings" => operational::settings(&mut c, rest),
        "firmware" => firmware::run(&mut c, rest),
        "overlay" => run_overlay(&mut c, rest),
        "ota" => match rest {
            [check, tail @ ..] if check == "check" => ota::check(&mut c, tail),
            [install, tail @ ..] if install == "install" => ota::install(&mut c, tail),
            _ => usage(),
        },
        "rpc" => match rest {
            [call, method] if call == "call" => c
                .rpc_call(method, b"", 5_000)
                .map(|p| String::from_utf8_lossy(&p).to_string())
                .map_err(String::from),
            [call, method, payload] if call == "call" => c
                .rpc_call(method, payload.as_bytes(), 5_000)
                .map(|p| String::from_utf8_lossy(&p).to_string())
                .map_err(String::from),
            _ => usage(),
        },
        // Command queues: e.g. `queue send scooter:state unlock` sends a manual
        // unlock; `lock`, `force-lock` and `lock-hibernate` use the same queue.
        "queue" => match rest {
            [verb, queue, payload, ..] if verb == "send" && rest.len() >= 3 => c
                .queue_send(queue, payload.as_bytes())
                .map(|_| "queued".to_string())
                .map_err(String::from),
            [verb, queue, ..] if verb == "recv" && rest.len() >= 2 => {
                let deadline = rest.get(2).and_then(|s| s.parse().ok()).unwrap_or(1);
                c.queue_receive(queue, deadline)
                    .map(|p| match p {
                        Some(b) => String::from_utf8_lossy(&b).into_owned(),
                        None => "empty".to_string(),
                    })
                    .map_err(String::from)
            }
            _ => usage(),
        },
        _ => usage(),
    };
    out
}

fn run_overlay(c: &mut Client, rest: &[String]) -> Result<String, String> {
    match rest.first().map(String::as_str) {
        Some("clear") if rest.len() == 1 => {
            c.state_push(
                StateKey::Dashboard,
                &[
                    ("overlay-title".into(), Val::Text(String::new())),
                    ("overlay-body".into(), Val::Text(String::new())),
                    ("overlay-caption".into(), Val::Text(String::new())),
                    ("overlay-busy".into(), Val::Bool(false)),
                    ("overlay-icon".into(), Val::Text(String::new())),
                ],
            )?;
            Ok("overlay cleared".to_string())
        }
        Some("show") => {
            let mut title: Option<String> = None;
            let mut body = String::new();
            let mut caption = String::new();
            let mut icon = String::new();
            let mut busy = false;
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--body" => {
                        i += 1;
                        body = rest
                            .get(i)
                            .ok_or_else(|| "overlay show: --body requires a value".to_string())?
                            .clone();
                    }
                    "--caption" => {
                        i += 1;
                        caption = rest
                            .get(i)
                            .ok_or_else(|| "overlay show: --caption requires a value".to_string())?
                            .clone();
                    }
                    "--icon" => {
                        i += 1;
                        icon = rest
                            .get(i)
                            .ok_or_else(|| "overlay show: --icon requires a value".to_string())?
                            .clone();
                    }
                    "--busy" => {
                        busy = true;
                    }
                    arg if arg.starts_with("--") => {
                        return Err(format!("overlay show: unknown flag {arg}"));
                    }
                    arg if title.is_none() => {
                        title = Some(arg.to_string());
                    }
                    other => {
                        return Err(format!("overlay show: unexpected argument {other}"));
                    }
                }
                i += 1;
            }
            let title = title
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| "overlay show: missing <TITLE>".to_string())?;
            c.state_push(
                StateKey::Dashboard,
                &[
                    ("overlay-title".into(), Val::Text(title)),
                    ("overlay-body".into(), Val::Text(body)),
                    ("overlay-caption".into(), Val::Text(caption)),
                    ("overlay-busy".into(), Val::Bool(busy)),
                    ("overlay-icon".into(), Val::Text(icon)),
                ],
            )?;
            Ok("overlay shown".to_string())
        }
        _ => Err("usage: scootie-cli overlay show <TITLE> [--body TEXT] [--caption TEXT] [--icon NAME] [--busy] | overlay clear".to_string()),
    }
}

fn with_key<F>(rest: &[String], f: F) -> Result<String, String>
where
    F: FnOnce(StateKey) -> Result<String, String>,
{
    let name = rest.first().ok_or("missing key")?;
    let key = state_key_from_wire(name).ok_or_else(|| format!("unknown state key: {name}"))?;
    f(key)
}

fn parse_fields(rest: &[String]) -> Result<Vec<(String, Val)>, String> {
    rest.iter()
        .map(|kv| {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| format!("expected k=v, got {kv:?}"))?;
            Ok((k.to_string(), parse_val(v)))
        })
        .collect()
}

fn parse_val(s: &str) -> Val {
    if let Ok(i) = s.parse::<i64>() {
        return Val::Int(i);
    }
    match s {
        "true" => Val::Bool(true),
        "false" => Val::Bool(false),
        _ => match s.parse::<f64>() {
            Ok(f) => Val::Float(f),
            Err(_) => Val::Text(s.to_string()),
        },
    }
}

fn fmt_val(v: &Val) -> String {
    match v {
        Val::Absent => "<deleted>".to_string(),
        other => other.to_string(),
    }
}

fn fmt_hash(h: &scootie_bus::broker::Hash) -> String {
    h.iter()
        .map(|(k, v)| format!("{k}={}", fmt_val(v)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn registry() -> String {
    let reg = scootie_bus::state_keys_capnp::REGISTRY
        .get()
        .expect("registry");
    let mut rows: Vec<String> = reg
        .iter()
        .map(|d| {
            let key = d.get_key().expect("key");
            format!(
                "{}\t{}",
                state_key_wire(key),
                d.get_owner().expect("owner").to_str().unwrap_or_default()
            )
        })
        .collect();
    rows.sort();
    rows.join("\n")
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-cli.rs"]
mod bin_tests;
