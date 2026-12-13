//! `scootie-cli` — the bus CLI client. It shows live vehicle state:
//! `scootie-cli get vehicle`, `scootie-cli watch vehicle`, `scootie-cli status`.

mod button;
mod firmware;
mod operational;
mod ota;
mod style;
mod table;

use std::fmt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use scootie_bus::args::{Arg, ArgError, Parser};
use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{state_key_from_wire, state_key_wire, BusError, DEFAULT_SOCKET};
use serde_json::{json, Map, Value};

use crate::style::{ColorMode, Style};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliError {
    Usage(String),
    Runtime(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

impl From<String> for CliError {
    fn from(msg: String) -> Self {
        Self::Runtime(msg)
    }
}

impl From<BusError> for CliError {
    fn from(err: BusError) -> Self {
        Self::Runtime(err.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RenderCtx {
    pub style: Style,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCli {
    socket: PathBuf,
    color_mode: ColorMode,
    json: bool,
    help: bool,
    cmd_args: Vec<String>,
}

/// Partition `raw` (i.e. `argv[1..]`) into global flag tokens and subcommand
/// tokens so global flags (`--socket`, `--color`, `--no-color`, `--json`,
/// `-h`/`--help`) work cleanly before or around subcommands without stealing
/// values belonging to subcommand flags (`--component`, `--swu`, `--body`,
/// `--caption`, `--icon`).
fn partition_global_args(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut global = Vec::new();
    let mut cmd = Vec::new();
    let mut after_double_dash = false;
    let mut seen_cmd = false;
    let mut i = 0;

    while i < raw.len() {
        let tok = raw[i].as_str();
        if after_double_dash {
            cmd.push(raw[i].clone());
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            if matches!(cmd.first().map(String::as_str), Some("ota" | "overlay")) {
                cmd.push(raw[i].clone());
            }
            i += 1;
            continue;
        }
        if seen_cmd
            && matches!(
                tok,
                "--component" | "--swu" | "--body" | "--caption" | "--icon"
            )
        {
            cmd.push(raw[i].clone());
            if i + 1 < raw.len() {
                cmd.push(raw[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if tok == "--socket" {
            global.push(raw[i].clone());
            if i + 1 < raw.len() {
                global.push(raw[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if tok.starts_with("--socket=") {
            global.push(raw[i].clone());
            i += 1;
            continue;
        }
        if tok == "--color" {
            if let Some(next) = raw.get(i + 1).map(String::as_str) {
                if matches!(next, "auto" | "always" | "never") {
                    global.push(raw[i].clone());
                    global.push(raw[i + 1].clone());
                    i += 2;
                    continue;
                }
            }
            global.push("--color=always".to_string());
            i += 1;
            continue;
        }
        if tok.starts_with("--color=") {
            global.push(raw[i].clone());
            i += 1;
            continue;
        }
        if tok == "--no-color"
            || tok.starts_with("--no-color=")
            || tok == "--json"
            || tok.starts_with("--json=")
            || tok == "-h"
            || tok == "--help"
        {
            global.push(raw[i].clone());
            i += 1;
            continue;
        }
        if !seen_cmd && tok.starts_with('-') && tok.len() > 1 {
            global.push(raw[i].clone());
            i += 1;
            continue;
        }
        seen_cmd = true;
        cmd.push(raw[i].clone());
        i += 1;
    }

    (global, cmd)
}

fn parse_cli(raw: &[String]) -> Result<ParsedCli, CliError> {
    let (global_tokens, cmd_args) = partition_global_args(raw);
    let mut socket = PathBuf::from(DEFAULT_SOCKET);
    let mut color_mode = ColorMode::Auto;
    let mut json = false;
    let mut help = false;

    let mut parser = Parser::new(&global_tokens);
    loop {
        match parser.next_arg() {
            Ok(None) => break,
            Ok(Some(Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => {
                    let val = parser
                        .take_value("--socket")
                        .map_err(|e| CliError::Usage(e.to_string()))?;
                    socket = PathBuf::from(val);
                }
                "--color" => {
                    color_mode = parser
                        .take_parsed::<ColorMode>("--color")
                        .map_err(|e| CliError::Usage(e.to_string()))?;
                }
                "--no-color" => {
                    if parser
                        .take_bool("--no-color")
                        .map_err(|e| CliError::Usage(e.to_string()))?
                    {
                        color_mode = ColorMode::Never;
                    }
                }
                "--json" => {
                    json = parser
                        .take_bool("--json")
                        .map_err(|e| CliError::Usage(e.to_string()))?;
                }
                other => {
                    let err = parser.unknown_flag(other);
                    return Err(CliError::Usage(err.to_string()));
                }
            },
            Ok(Some(Arg::Positional(p))) => {
                return Err(CliError::Usage(
                    ArgError::UnexpectedPositional(p.to_string()).to_string(),
                ));
            }
            Err(ArgError::Help) => {
                help = true;
                break;
            }
            Err(e) => return Err(CliError::Usage(e.to_string())),
        }
    }

    Ok(ParsedCli {
        socket,
        color_mode,
        json,
        help,
        cmd_args,
    })
}

fn format_top_help(style: Style) -> String {
    let title = format!(
        "{} — live vehicle state, diagnostics and bus client",
        style.cyan_bold("scootie-cli")
    );
    let usage_line = format!(
        "{} scootie-cli [OPTIONS] <COMMAND>",
        style.cyan_bold("Usage:")
    );

    let sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Options",
            &[
                (
                    "--socket PATH",
                    "Bus socket path (default: /run/scootie/bus.sock)",
                ),
                (
                    "--color[=auto|always|never]",
                    "Colorize output (respects NO_COLOR)",
                ),
                ("--no-color", "Disable ANSI colors"),
                ("--json", "Emit JSON output on supported read commands"),
                ("-h, --help", "Show help for scootie-cli or a subcommand"),
            ],
        ),
        (
            "Overview",
            &[
                (
                    "status",
                    "Consolidated vehicle, battery, connectivity and fault summary",
                ),
                ("version", "Board, component firmware and OTA status"),
                (
                    "broker [status]",
                    "Broker settings readiness and seeded field count",
                ),
            ],
        ),
        (
            "Vehicle Control",
            &[
                (
                    "lock | unlock | open",
                    "Queue guarded vehicle lock/unlock or seatbox open",
                ),
                (
                    "vehicle [status|lock|unlock|open]",
                    "Show vehicle sensors or queue a vehicle command",
                ),
                (
                    "overlay show|clear",
                    "Show or clear a dashboard message overlay",
                ),
                (
                    "button ACTION BUTTON",
                    "Inject bench brake input (see 'help button')",
                ),
            ],
        ),
        (
            "Diagnostics",
            &[
                (
                    "battery [status] [ID ...]",
                    "Battery charge, electrical metrics and faults (0, 1, aux, cb)",
                ),
                (
                    "modem [status|enable|disable|apn]",
                    "Cellular modem status, control and APN settings",
                ),
                ("gps [status]", "GPS receiver state, fix and position"),
                ("faults [GROUP ...]", "List currently reported faults"),
                (
                    "fault raise|clear GROUP CODE",
                    "Raise or clear a fault in a group",
                ),
                (
                    "diag battery|version|modem|gps|faults",
                    "Diagnostic aliases for inspection commands",
                ),
            ],
        ),
        (
            "Settings & OTA",
            &[
                (
                    "settings [list|get|set]",
                    "View or update validated settings",
                ),
                (
                    "ota check|install",
                    "Trigger OTA checks or install a local/remote release",
                ),
                (
                    "firmware [status|update|force-install]",
                    "Inspect or flash nRF52 Bluetooth firmware",
                ),
            ],
        ),
        (
            "Low-level Bus",
            &[
                ("keys", "List all bus state keys and their owners"),
                ("get KEY", "Print raw key=value state hash"),
                (
                    "watch KEY [FIELD]",
                    "Stream live state deltas until interrupted",
                ),
                ("push KEY k=v ...", "Push fields to a state hash"),
                ("seed KEY k=v ...", "Seed absent fields in a state hash"),
                ("rpc call METHOD [PAYLOAD]", "Invoke a broker RPC method"),
                ("queue send|recv", "Send to or receive from a command queue"),
            ],
        ),
    ];

    let col_width = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(k, _)| k.chars().count()))
        .max()
        .unwrap_or(0);

    let mut out = vec![title, String::new(), usage_line];
    for (heading, rows) in sections {
        out.push(String::new());
        out.push(format!("{}:", style.cyan_bold(heading)));
        let styled_rows: Vec<(String, String)> = rows
            .iter()
            .map(|(cmd, desc)| (style.bold(cmd), (*desc).to_string()))
            .collect();
        out.push(table::render_with_width(2, col_width, &styled_rows));
    }
    out.push(String::new());
    out.push(
        style
            .dim("Run 'scootie-cli help <command>' or 'scootie-cli <command> --help' for details."),
    );
    out.join("\n")
}

fn help(group: &str, style: Style) -> String {
    let body: Option<&'static str> = match group {
        "status" => Some("status\nShow consolidated vehicle, battery, connectivity and fault summary.\nSupports --json."),
        "button" => Some(button::HELP),
        "battery" | "batteries" => Some("battery [status] [0|1|aux|cb ...]\nShow charge, electrical measurements and reported pack faults.\nSupports --json."),
        "vehicle" => Some("vehicle [status|lock|unlock|open]\nShow vehicle sensors or queue guarded vehicle/seatbox requests.\nControls queue guarded requests; use status to check the outcome.\nSupports --json for status."),
        "lock" => Some("lock\nQueue a guarded vehicle lock request on scooter:state.\nCompletion is asynchronous; check 'vehicle status' for the outcome."),
        "unlock" => Some("unlock\nQueue a guarded vehicle unlock request on scooter:state.\nCompletion is asynchronous; check 'vehicle status' for the outcome."),
        "open" => Some("open\nQueue a guarded seatbox open request on scooter:seatbox.\nCompletion is asynchronous; check 'vehicle status' for the outcome."),
        "modem" => Some("modem [status|enable|disable]\nmodem apn [get]\nmodem apn set <APN>\nUse an empty quoted APN to clear the override. Saved settings are applied asynchronously.\nEnable/disable queue requests; check modem status for the outcome.\nSupports --json for status and apn get."),
        "settings" => Some("settings [list]\nsettings get [KEY ...]\nsettings set <KEY> <VALUE>\nSingle-key get prints its bare value; list/get without keys groups by namespace.\nSupports --json for list and get."),
        "gps" => Some("gps [status]\nShow receiver state, fix, satellites and position when a fix exists.\nSupports --json."),
        "fault" | "faults" => Some("faults [GROUP ...]\nfault [list [GROUP ...]]\nfault raise <GROUP> <CODE>\nfault clear <GROUP> <CODE>\nLists currently reported faults; empty sets do not prove hardware health.\nSupports --json for listing."),
        "diag" => Some("diag battery [0|1|aux|cb ...]\ndiag version\ndiag modem\ndiag gps\ndiag faults [GROUP ...]\nSupports --json."),
        "version" => Some("version [status]\nShow board, component firmware and OTA update status.\nSupports --json."),
        "broker" => Some("broker [status]\nShow broker settings readiness and seeded field count.\nSupports --json."),
        "keys" => Some("keys\nList all registered bus state keys and their owning services.\nSupports --json."),
        "queue" => Some("queue send <QUEUE> <PAYLOAD>\nqueue recv <QUEUE> [WAIT_MS]\nSend raw bytes to a command queue or receive with an optional wait timeout in ms (default: 1)."),
        "ota" => Some(ota::HELP),
        "firmware" => Some(firmware::HELP),
        "overlay" => Some("overlay show <TITLE> [--body TEXT] [--caption TEXT] [--icon NAME] [--busy]\noverlay clear\nShow or clear a full-screen dashboard message overlay."),
        "rpc" => Some("rpc call <METHOD> [PAYLOAD]\nInvoke a broker RPC method with an optional payload."),
        "get" => Some("get <STATE_KEY>\nPrint a raw state hash as key=value lines (script-safe when piped).\nFor a setting, use settings get <KEY>. Supports --json."),
        "push" | "seed" => Some("push <STATE_KEY> k=v [k=v ...]\nseed <STATE_KEY> k=v [k=v ...]\nPush fields to a state hash, or seed only absent fields."),
        "watch" => Some("watch <STATE_KEY> [FIELD]\nStream timestamped state changes until interrupted.\nSupports --json for newline-delimited JSON deltas."),
        _ => None,
    };
    match body {
        Some(text) => text.to_string(),
        None => format_top_help(style),
    }
}

/// The applet entry point. `args` is the full argv: `args[0]` is
/// `scootie-cli`; everything after it is the command line.
pub fn applet_main(args: Vec<String>) -> i32 {
    match run(args) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            0
        }
        Err(CliError::Usage(msg)) => {
            eprintln!("scootie-cli: {msg}");
            2
        }
        Err(CliError::Runtime(msg)) => {
            eprintln!("scootie-cli: {msg}");
            1
        }
    }
}

/// The applet body, without process exits, so harnesses and tests can drive
/// the shipped CLI in-process.
fn run(args: Vec<String>) -> Result<String, CliError> {
    let tail: Vec<String> = args.into_iter().skip(1).collect();
    let parsed = parse_cli(&tail)?;
    let style = Style::new(parsed.color_mode.resolve());
    let ctx = RenderCtx {
        style,
        json: parsed.json,
    };

    if parsed.help {
        let topic = parsed.cmd_args.first().map(String::as_str).unwrap_or("");
        return Ok(help(topic, style));
    }
    if parsed.cmd_args.is_empty() {
        return Ok(help("", style));
    }
    if parsed.cmd_args[0] == "help" {
        let topic = parsed.cmd_args.get(1).map(String::as_str).unwrap_or("");
        return Ok(help(topic, style));
    }
    if parsed.cmd_args.len() == 2 && parsed.cmd_args[1] == "help" {
        return Ok(help(&parsed.cmd_args[0], style));
    }

    let cmd = parsed.cmd_args[0].as_str();
    let rest = &parsed.cmd_args[1..];

    if cmd == "keys" {
        if !rest.is_empty() {
            return Err(CliError::Usage("usage: scootie-cli keys".to_string()));
        }
        return registry(ctx);
    }

    let mut c = Client::connect(&parsed.socket)
        .map_err(|e| CliError::Runtime(format!("connect {}: {e}", parsed.socket.display())))?;

    match cmd {
        "button" => button::run(&mut c, rest, style),
        "batteries" | "battery" => operational::batteries(&mut c, rest, ctx),
        "version" => operational::version(&mut c, rest, ctx),
        "vehicle" => operational::vehicle(&mut c, rest, ctx),
        "modem" => operational::modem(&mut c, rest, ctx),
        "lock" | "unlock" | "open" => {
            if !rest.is_empty() {
                return Err(CliError::Usage(format!("usage: scootie-cli {cmd}")));
            }
            operational::command(&mut c, cmd, style)
        }
        "diag" => match rest.first().map(String::as_str) {
            Some("battery") => operational::batteries(&mut c, &rest[1..], ctx),
            Some("version") => operational::version(&mut c, &rest[1..], ctx),
            Some("modem") => operational::modem(&mut c, &rest[1..], ctx),
            Some("gps") => operational::gps(&mut c, &rest[1..], ctx),
            Some("faults") => operational::faults(&mut c, &rest[1..], ctx),
            _ => Err(CliError::Usage(help("diag", Style::plain()))),
        },
        "status" => {
            if !rest.is_empty() {
                return Err(CliError::Usage("usage: scootie-cli status".to_string()));
            }
            operational::status(&mut c, ctx)
        }
        "gps" => operational::gps(&mut c, rest, ctx),
        "faults" => operational::faults(&mut c, rest, ctx),
        "broker" => {
            if !(rest.is_empty() || rest == ["status"]) {
                return Err(CliError::Usage(
                    "usage: scootie-cli broker [status]".to_string(),
                ));
            }
            let (ready, n) = c.status()?;
            format_broker_status(ready, n, ctx)
        }
        "get" => {
            if rest.len() != 1 {
                return Err(CliError::Usage(
                    "usage: scootie-cli get <STATE_KEY>".to_string(),
                ));
            }
            with_key(rest, |k| {
                let h = c.state_get(k)?;
                if ctx.json {
                    pretty_json(&hash_to_json(&h))
                } else {
                    Ok(fmt_hash(&h, style))
                }
            })
        }
        "push" => with_key(rest, |k| {
            let fields = parse_fields(&rest[1..])?;
            let ch = c.state_push(k, &fields)?;
            Ok(if ch.is_empty() {
                style.dim("no change")
            } else {
                ch.join(" ")
            })
        }),
        "seed" => with_key(rest, |k| {
            let fields = parse_fields(&rest[1..])?;
            let s = c.seed_if_absent(k, &fields)?;
            Ok(if s.is_empty() {
                style.dim("nothing seeded")
            } else {
                s.iter()
                    .map(|(n, v)| style.kv_delta(n, &fmt_val(v)))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        }),
        "watch" => {
            if rest.is_empty() || rest.len() > 2 {
                return Err(CliError::Usage(
                    "usage: scootie-cli watch <STATE_KEY> [FIELD]".to_string(),
                ));
            }
            with_key(rest, |k| {
                let field = rest.get(1).cloned().unwrap_or_default();
                c.state_subscribe(k, &field)?;
                loop {
                    match c.next_notification() {
                        Ok(Notification::StateDelta { key, changed }) => {
                            let ts = wall_hms();
                            println!("{}", fmt_watch_line(&ts, key, &changed, ctx));
                        }
                        Ok(_) => {}
                        Err(BusError::Idle) => continue,
                        Err(e) => return Err(CliError::Runtime(e.to_string())),
                    }
                }
            })
        }
        "fault" => match rest {
            [] => operational::faults(&mut c, &[], ctx),
            [list, groups @ ..] if list == "list" => operational::faults(&mut c, groups, ctx),
            [verb, group, code] if matches!(verb.as_str(), "raise" | "clear") => {
                let changed = if verb == "raise" {
                    c.fault_raise(group, code)?
                } else {
                    c.fault_clear(group, code)?
                };
                Ok(if changed {
                    style.green("changed")
                } else {
                    style.dim("unchanged")
                })
            }
            _ => Err(CliError::Usage(help("fault", Style::plain()))),
        },
        "settings" => operational::settings(&mut c, rest, ctx),
        "firmware" => firmware::run(&mut c, rest, ctx),
        "overlay" => run_overlay(&mut c, rest, style),
        "ota" => match rest {
            [check, tail @ ..] if check == "check" => ota::check(&mut c, tail, style),
            [install, tail @ ..] if install == "install" => ota::install(&mut c, tail, style),
            _ => Err(CliError::Usage(
                "usage: scootie-cli ota check [--component mdb|dbc|all] | ota install <source> [--component mdb|dbc] [--swu PATH]".to_string(),
            )),
        },
        "rpc" => match rest {
            [call, method] if call == "call" => {
                let p = c.rpc_call(method, b"", 5_000)?;
                Ok(String::from_utf8_lossy(&p).to_string())
            }
            [call, method, payload] if call == "call" => {
                let p = c.rpc_call(method, payload.as_bytes(), 5_000)?;
                Ok(String::from_utf8_lossy(&p).to_string())
            }
            _ => Err(CliError::Usage(
                "usage: scootie-cli rpc call <METHOD> [PAYLOAD]".to_string(),
            )),
        },
        // Command queues: e.g. `queue send scooter:state unlock` sends a manual
        // unlock; `lock`, `force-lock` and `lock-hibernate` use the same queue.
        "queue" => run_queue(&mut c, rest, style),
        other => Err(CliError::Usage(format!(
            "unknown command {other:?}\n{}",
            help("", Style::plain())
        ))),
    }
}

fn format_broker_status(
    ready: bool,
    seeded_fields: u32,
    ctx: RenderCtx,
) -> Result<String, CliError> {
    if ctx.json {
        return pretty_json(&json!({
            "settings_ready": ready,
            "seeded_fields": seeded_fields,
        }));
    }
    // Preserve machine-parsable `settings-ready=true seeded-fields=N` when
    // piped / non-colored (required by tools/bench-check.sh:89).
    if !ctx.style.is_colored() {
        return Ok(format!(
            "settings-ready={ready} seeded-fields={seeded_fields}"
        ));
    }
    let ready_badge = if ready {
        ctx.style.badge_ok("true")
    } else {
        ctx.style.badge_warn("false")
    };
    Ok(table::section(
        ctx.style,
        "Broker",
        None,
        &[
            ("Settings ready", ready_badge),
            ("Seeded fields", ctx.style.bold(&seeded_fields.to_string())),
        ],
    ))
}

fn run_queue(c: &mut Client, rest: &[String], style: Style) -> Result<String, CliError> {
    match rest {
        [verb, queue, payload] if verb == "send" => {
            c.queue_send(queue, payload.as_bytes())?;
            Ok(style.green("queued"))
        }
        [verb, queue] if verb == "recv" => {
            let p = c.queue_receive(queue, 1)?;
            Ok(match p {
                Some(b) => String::from_utf8_lossy(&b).into_owned(),
                None => style.dim("empty"),
            })
        }
        [verb, queue, wait_raw] if verb == "recv" => {
            let deadline = wait_raw.parse::<u64>().map_err(|_| {
                CliError::Usage(format!(
                    "queue recv: invalid WAIT_MS {wait_raw:?} (expected non-negative integer)"
                ))
            })?;
            let p = c.queue_receive(queue, deadline)?;
            Ok(match p {
                Some(b) => String::from_utf8_lossy(&b).into_owned(),
                None => style.dim("empty"),
            })
        }
        _ => Err(CliError::Usage(
            "usage: scootie-cli queue send <QUEUE> <PAYLOAD> | queue recv <QUEUE> [WAIT_MS]"
                .to_string(),
        )),
    }
}

fn run_overlay(c: &mut Client, rest: &[String], style: Style) -> Result<String, CliError> {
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
            Ok(style.green("overlay cleared"))
        }
        Some("show") => {
            let mut title: Option<String> = None;
            let mut body = String::new();
            let mut caption = String::new();
            let mut icon = String::new();
            let mut busy = false;

            let mut parser = Parser::new(&rest[1..]);
            while let Some(arg) = parser
                .next_arg()
                .map_err(|e| CliError::Usage(format!("overlay show: {e}")))?
            {
                match arg {
                    Arg::Flag(flag) => match flag.as_ref() {
                        "--body" => {
                            body = parser.take_value("--body").map_err(|_| {
                                CliError::Usage("overlay show: --body requires a value".to_string())
                            })?;
                        }
                        "--caption" => {
                            caption = parser.take_value("--caption").map_err(|_| {
                                CliError::Usage(
                                    "overlay show: --caption requires a value".to_string(),
                                )
                            })?;
                        }
                        "--icon" => {
                            icon = parser.take_value("--icon").map_err(|_| {
                                CliError::Usage("overlay show: --icon requires a value".to_string())
                            })?;
                        }
                        "--busy" => {
                            busy = parser
                                .take_bool("--busy")
                                .map_err(|e| CliError::Usage(format!("overlay show: {e}")))?;
                        }
                        other => {
                            let _ = parser.unknown_flag(other);
                            return Err(CliError::Usage(format!(
                                "overlay show: unknown flag {other}"
                            )));
                        }
                    },
                    Arg::Positional(arg) if title.is_none() => {
                        title = Some(arg.to_string());
                    }
                    Arg::Positional(other) => {
                        return Err(CliError::Usage(format!(
                            "overlay show: unexpected argument {other}"
                        )));
                    }
                }
            }
            let title = title
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| CliError::Usage("overlay show: missing <TITLE>".to_string()))?;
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
            Ok(style.green("overlay shown"))
        }
        _ => Err(CliError::Usage(
            "usage: scootie-cli overlay show <TITLE> [--body TEXT] [--caption TEXT] [--icon NAME] [--busy] | overlay clear".to_string(),
        )),
    }
}

fn with_key<F>(rest: &[String], f: F) -> Result<String, CliError>
where
    F: FnOnce(StateKey) -> Result<String, CliError>,
{
    let name = rest
        .first()
        .ok_or_else(|| CliError::Usage("missing state key".to_string()))?;
    let key = state_key_from_wire(name)
        .ok_or_else(|| CliError::Usage(format!("unknown state key: {name}")))?;
    f(key)
}

fn parse_fields(rest: &[String]) -> Result<Vec<(String, Val)>, CliError> {
    rest.iter()
        .map(|kv| {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| CliError::Usage(format!("expected k=v, got {kv:?}")))?;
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

pub(crate) fn raw_value(h: &Hash, name: &str) -> Option<String> {
    match h.get(name) {
        Some(Val::Text(v)) if !v.is_empty() => Some(v.clone()),
        Some(Val::Int(v)) => Some(v.to_string()),
        Some(Val::Float(v)) => Some(v.to_string()),
        Some(Val::Bool(v)) => Some(v.to_string()),
        _ => None,
    }
}

pub(crate) fn fmt_val(v: &Val) -> String {
    match v {
        Val::Absent => "<deleted>".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn val_to_json(v: &Val) -> Value {
    match v {
        Val::Text(s) => Value::String(s.clone()),
        Val::Int(i) => json!(*i),
        Val::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Val::Bool(b) => Value::Bool(*b),
        Val::Absent => Value::Null,
    }
}

pub(crate) fn hash_to_json(h: &Hash) -> Value {
    let mut map = Map::new();
    for (k, v) in h {
        map.insert(k.clone(), val_to_json(v));
    }
    Value::Object(map)
}

pub(crate) fn pretty_json(v: &Value) -> Result<String, CliError> {
    serde_json::to_string_pretty(v).map_err(|e| CliError::Runtime(format!("json encode: {e}")))
}

fn fmt_hash(h: &Hash, style: Style) -> String {
    h.iter()
        .map(|(k, v)| style.kv_raw(k, &fmt_val(v)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn wall_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() % 86_400)
        .unwrap_or(0);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn fmt_watch_line(
    timestamp: &str,
    key: StateKey,
    changed: &[(String, Val)],
    ctx: RenderCtx,
) -> String {
    let wire = state_key_wire(key);
    if ctx.json {
        let mut fields = Map::new();
        for (k, v) in changed {
            fields.insert(k.clone(), val_to_json(v));
        }
        return json!({
            "time": timestamp,
            "key": wire,
            "changed": Value::Object(fields),
        })
        .to_string();
    }
    let pairs = changed
        .iter()
        .map(|(n, v)| ctx.style.kv_delta(n, &fmt_val(v)))
        .collect::<Vec<_>>()
        .join(" ");
    if pairs.is_empty() {
        format!(
            "{} {}",
            ctx.style.dim(timestamp),
            ctx.style.cyan_bold(&wire)
        )
    } else {
        format!(
            "{} {} {pairs}",
            ctx.style.dim(timestamp),
            ctx.style.cyan_bold(&wire)
        )
    }
}

fn registry(ctx: RenderCtx) -> Result<String, CliError> {
    let reg = scootie_bus::state_keys_capnp::REGISTRY
        .get()
        .map_err(|e| CliError::Runtime(format!("state key registry: {e}")))?;
    let mut rows: Vec<(String, String)> = Vec::with_capacity(reg.len() as usize);
    for d in reg.iter() {
        let key = d
            .get_key()
            .map_err(|e| CliError::Runtime(format!("state key registry entry: {e}")))?;
        let owner = d
            .get_owner()
            .map_err(|e| CliError::Runtime(format!("state key owner: {e}")))?
            .to_str()
            .unwrap_or_default()
            .to_string();
        rows.push((state_key_wire(key).to_string(), owner));
    }
    rows.sort();

    if ctx.json {
        let items: Vec<Value> = rows
            .into_iter()
            .map(|(key, owner)| json!({ "key": key, "owner": owner }))
            .collect();
        return pretty_json(&Value::Array(items));
    }

    Ok(table::columns(ctx.style, ("KEY", "OWNER"), &rows))
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-cli.rs"]
mod bin_tests;
