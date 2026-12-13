//! `scootie-link`'s applet entry point — see `lib.rs` for what the entry points
//! replace.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use scootie_bus::args::{Arg, ArgError, Parser};

use crate::link::{self, Manage, Monitor, PppdMode};
use crate::netcfg::Netcfg;
use crate::plan::{Plan, Role};
use crate::put::Put;
use crate::tools::{Paths, Tools};
use crate::version::Version;

const USAGE: &str = "\
scootie-link — the board-to-board link and its boot steps

usage:
  scootie-link netcfg     --role <mdb|dbc> [--tools DIR] [--sysroot DIR]
                        [--wan-iface IFACE] [--usb0-gate <auto|vehicle|netcfg>]
  scootie-link netcfg-iface [--role <mdb|dbc>] [--tools DIR] [--sysroot DIR]
                        (the usb0 udev `add` path; no-op unless dbc)
  scootie-link usb0-mdb  [--role <mdb|dbc>] [--tools DIR] [--sysroot DIR]
                        (the MDB usb0 udev path after a USB session; no-op
                        unless mdb)
  scootie-link manage     --role <mdb|dbc> --socket PATH [--tools DIR] [--sysroot DIR]
                        [--interval-ms N] [--pppd <gated|always>]
  scootie-link route-monitor --role <mdb|dbc> [--tools DIR] [--sysroot DIR]
                        [--interval-ms N] [--once]
  scootie-link link-route <up|down> [--tools DIR] [args…]
  scootie-link put        --host H --src FILE --dst PATH [--tools DIR]
  scootie-link version    --role <mdb|dbc> --socket PATH [--sysroot DIR]

options:
  --tools DIR    resolve ip/udhcpd/iptables-restore/ip6tables-restore/ssh/ping/wg-quick/wg/s6-svc/s6-svstat in DIR
                 (tests point this at stub tools; on target it is omitted and
                 tools are found on PATH)
  --sysroot DIR  root for filesystem checks (/sys/class/net/usb0, /etc/os-release)
";

/// The applet entry point. `args` is the full argv: `args[0]` is
/// `scootie-link`, followed by the subcommand and flags in order.
pub fn applet_main(args: Vec<String>) -> i32 {
    run(args.into_iter().skip(1).collect())
}

fn run(argv: Vec<String>) -> i32 {
    let args = Args::parse(&argv);
    if args.help {
        print!("{USAGE}");
        return 0;
    }
    let Some(cmd) = args.positional.first().cloned() else {
        eprint!("{USAGE}");
        return 2;
    };
    match cmd.as_str() {
        "help" => {
            print!("{USAGE}");
            0
        }
        "netcfg" => netcfg(&args),
        "netcfg-iface" => netcfg_iface(&args),
        "usb0-mdb" => usb0_mdb(&args),
        "manage" => manage(&args),
        "route-monitor" => route_monitor(&args),
        "link-route" => link_route(&args),
        "put" => put(&args),
        "version" => version(&args),
        other => {
            eprintln!("scootie-link: unknown command {other:?}\n");
            eprint!("{USAGE}");
            2
        }
    }
}

fn netcfg(args: &Args) -> i32 {
    let paths = args.paths();
    let role = match args.role(&paths) {
        Some(r) => r,
        None => {
            return args
                .usage("netcfg needs --role <mdb|dbc> (or SCOOTIE_ROLE in /etc/scootie/netcfg)")
        }
    };
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    let step = Netcfg {
        role,
        tools,
        paths,
        wan_iface: args.string("wan-iface", "wwan0"),
        link_owner: match args.string("usb0-gate", "auto").as_str() {
            "auto" => None,
            "vehicle" => Some(true),
            "netcfg" => Some(false),
            other => {
                return args.usage(&format!("--usb0-gate {other:?} (want auto|vehicle|netcfg)"))
            }
        },
    };
    step.run()
}

/// The udev rule's entry point: link-up + the two DBC addresses +
/// the default route + the DBC resolver, and nothing else — no `lo` address, no
/// firewall, no `udhcpd`, no WireGuard, no bus, no wait. The resolver is a file
/// write, not a process call, so the event path still issues exactly four `ip`
/// commands.
///
/// Defence in depth: the rule is installed on the DBC only, but a hand-copied
/// rule (or a bench sysroot) must not re-address `usb0` on the MDB — that would
/// duplicate the server addresses and replace the WAN default route.
fn netcfg_iface(args: &Args) -> i32 {
    let paths = args.paths();
    match args.role(&paths) {
        Some(Role::Dbc) => {}
        other => {
            log::warn!("scootie-link: netcfg-iface: role {other:?}, not dbc; leaving usb0 alone");
            return 0;
        }
    }
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    crate::netcfg::apply_iface(&paths, &tools)
}

/// The MDB udev path: re-add the two `usb0` addresses when the netdev
/// reappears. A silent no-op on the DBC — the rule is installed on the
/// MDB only, but a hand-copied rule must not duplicate the server addresses.
fn usb0_mdb(args: &Args) -> i32 {
    let paths = args.paths();
    if args.role(&paths) != Some(Role::Mdb) {
        return 0;
    }
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    crate::netcfg::reapply_mdb(&tools);
    0
}

fn manage(args: &Args) -> i32 {
    let paths = args.paths();
    let Some(role) = args.role(&paths) else {
        return args
            .usage("manage needs --role <mdb|dbc> (or SCOOTIE_ROLE in /etc/scootie/netcfg)");
    };
    let Some(socket) = args.opt("socket").map(PathBuf::from) else {
        return args.usage("manage needs --socket PATH");
    };
    // Default per board: the MDB's link is gated on the dashboard's power, the
    // DBC's is not.
    let pppd = match args.opt("pppd").as_deref() {
        None if role == Role::Mdb => PppdMode::Gated,
        None => PppdMode::Always,
        Some(raw) => match PppdMode::parse(raw) {
            Some(mode) => mode,
            None => return args.usage(&format!("--pppd {raw:?} (want gated|always)")),
        },
    };
    let step = Manage {
        role,
        socket,
        paths,
        interval: Duration::from_millis(args.num("interval-ms", 2000)),
        pppd,
    };
    step.run()
}

/// The route monitor on its own. `manage` runs the same monitor beside the
/// power watcher; this entry point exists so the monitor can be exercised (and
/// run once) without a bus.
fn route_monitor(args: &Args) -> i32 {
    let paths = args.paths();
    let Some(role) = args.role(&paths) else {
        return args.usage(
            "route-monitor needs --role <mdb|dbc> (or SCOOTIE_ROLE in /etc/scootie/netcfg)",
        );
    };
    let probe_addr = match args.opt("probe-addr") {
        None => None,
        Some(raw) => match raw.parse::<std::net::SocketAddr>() {
            Ok(addr) => Some(addr),
            Err(_) => return args.usage(&format!("--probe-addr {raw:?} (want ip:port)")),
        },
    };
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    let monitor = Monitor {
        plan: Plan::for_role(role),
        paths,
        tools,
        interval: Duration::from_millis(args.num("interval-ms", 2000)),
        once: args.flag("once"),
        probe_addr,
    };
    monitor.run()
}

fn link_route(args: &Args) -> i32 {
    let up = match args.positional.get(1).map(String::as_str) {
        Some("up") => true,
        Some("down") => false,
        _ => return args.usage("link-route needs <up|down>"),
    };
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    link::link_route(up, &tools, &args.positional[2..])
}

fn put(args: &Args) -> i32 {
    let (Some(host), Some(src), Some(dst)) = (args.opt("host"), args.opt("src"), args.opt("dst"))
    else {
        return args.usage("put needs --host H --src FILE --dst PATH");
    };
    let tools = Tools::new(args.opt("tools").map(PathBuf::from));
    let step = Put {
        host,
        src: PathBuf::from(src),
        dst,
        tries: 3,
    };
    step.run(&tools, false)
}

fn version(args: &Args) -> i32 {
    let paths = args.paths();
    let Some(role) = args.role(&paths) else {
        return args
            .usage("version needs --role <mdb|dbc> (or SCOOTIE_ROLE in /etc/scootie/netcfg)");
    };
    let Some(socket) = args.opt("socket").map(PathBuf::from) else {
        return args.usage("version needs --socket PATH");
    };
    Version {
        role,
        socket,
        paths,
    }
    .run()
}

/// CLI options parsed via [`scootie_bus::args::Parser`] across all subcommands.
struct Args {
    flags: BTreeMap<String, String>,
    positional: Vec<String>,
    help: bool,
}

impl Args {
    fn parse(argv: &[String]) -> Args {
        let mut flags = BTreeMap::new();
        let mut positional = Vec::new();
        let mut help = false;
        let mut parser = Parser::new(argv);
        loop {
            match parser.next_arg() {
                Ok(None) => break,
                Ok(Some(Arg::Flag(flag))) => match flag.as_ref() {
                    "--once" => {
                        if parser.take_bool("--once").unwrap_or(true) {
                            flags.insert("once".to_string(), String::new());
                        }
                    }
                    "--role" | "--tools" | "--sysroot" | "--wan-iface" | "--usb0-gate"
                    | "--socket" | "--interval-ms" | "--pppd" | "--host" | "--src" | "--dst"
                    | "--probe-addr" => {
                        let name = flag.trim_start_matches('-').to_string();
                        if let Ok(val) = parser.take_value(flag.as_ref()) {
                            flags.insert(name, val);
                        }
                    }
                    other => {
                        let _ = parser.unknown_flag(other);
                    }
                },
                Ok(Some(Arg::Positional(pos))) => {
                    positional.push(pos.to_string());
                }
                Err(ArgError::Help) => {
                    help = true;
                    break;
                }
                Err(_) => {}
            }
        }
        Args {
            flags,
            positional,
            help,
        }
    }

    fn opt(&self, k: &str) -> Option<String> {
        self.flags.get(k).filter(|v| !v.is_empty()).cloned()
    }

    fn string(&self, k: &str, default: &str) -> String {
        self.opt(k).unwrap_or_else(|| default.to_string())
    }

    fn num(&self, k: &str, default: u64) -> u64 {
        self.opt(k).and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    fn flag(&self, k: &str) -> bool {
        self.flags.contains_key(k) && self.flags[k].is_empty()
    }

    fn role(&self, paths: &Paths) -> Option<Role> {
        self.opt("role")
            .and_then(|r| Role::parse(&r))
            .or_else(|| crate::plan::role_from_config(paths))
    }

    fn paths(&self) -> Paths {
        Paths::new(
            self.opt("tools").map(PathBuf::from),
            self.opt("sysroot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/")),
        )
    }

    fn usage(&self, msg: &str) -> i32 {
        eprintln!("scootie-link: {msg}");
        2
    }
}

#[cfg(test)]
#[path = "../tests/unit/main_tests.rs"]
mod tests;
