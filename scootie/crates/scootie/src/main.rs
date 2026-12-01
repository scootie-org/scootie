//! `scootie` — one binary, one applet per invocation.
//!
//! The applet set is fixed at build time from `applets.toml`; `build.rs` emits
//! a dispatch table with an arm per enabled feature only (see `ENABLED`). Two
//! invocation shapes resolve to the same applet:
//!
//! * `scootie-<applet> …` (the `/usr/bin` symlink every s6 fragment execs):
//!   `argv[0]`'s basename names the applet;
//! * `scootie <applet> …`: `argv[1]` names it, and the dispatched argv is
//!   `["scootie-<applet>"] ++ argv[2..]`.
//!
//! Resolution and `--list` run *before* log initialisation: an unknown
//! applet or a listing must never depend on `--log-level` parsing.

mod comm;

include!(concat!(env!("OUT_DIR"), "/applets.rs"));

use std::process;

const PROGRAM: &str = "scootie";

/// `argv[0]`'s basename: `/usr/bin/scootie-alarm` -> `scootie-alarm`.
fn basename(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn list_enabled() -> i32 {
    // Already sorted bytewise by build.rs: one name per line, no header.
    for (name, _) in ENABLED {
        println!("{name}");
    }
    0
}

fn unknown(name: &str) -> i32 {
    eprintln!("{PROGRAM}: unknown applet '{name}' (try '{PROGRAM} --list')");
    2
}

fn disabled(name: &str) -> i32 {
    eprintln!("{PROGRAM}: applet '{name}' is not built into this binary");
    2
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let arg0 = argv.first().map_or(PROGRAM, String::as_str);
    let basename = basename(arg0);

    // Resolve the applet and the argv its `applet_main` receives.
    let (applet, dispatched): (String, Vec<String>) =
        if let Some(name) = basename.strip_prefix("scootie-") {
            if name.is_empty() {
                exit(unknown(basename));
            }
            // Normalise argv[0] to the bare applet name: usage strings must not
            // depend on the directory the symlink was reached through.
            let mut dispatched = argv.clone();
            dispatched[0] = format!("scootie-{name}");
            (name.to_string(), dispatched)
        } else if basename == PROGRAM {
            match argv.get(1).map(String::as_str) {
                // --list is answered before logging is touched.
                Some("--list") => exit(list_enabled()),
                Some(name) => {
                    let mut dispatched = argv[2..].to_vec();
                    dispatched.insert(0, format!("scootie-{name}"));
                    (name.to_string(), dispatched)
                }
                None => {
                    eprintln!("{PROGRAM}: no applet given (try '{PROGRAM} --list')");
                    exit(2);
                }
            }
        } else {
            // Some other argv[0]: neither a symlink nor the multicall name.
            exit(unknown(basename));
        };

    let Some(applet_main) = ENABLED
        .iter()
        .find(|entry| entry.0 == applet.as_str())
        .map(|entry| entry.1)
    else {
        let known = KNOWN.contains(&applet.as_str());
        exit(if known {
            disabled(&applet)
        } else {
            unknown(&applet)
        });
    };

    // Logging is initialised exactly once, here; applets receive the argv with
    // its log flags stripped.
    let argv = scootie_log::init_cli_from(dispatched);
    comm::set_process_name(&format!("scootie-{applet}"));
    exit(applet_main(argv));
}

fn exit(code: i32) -> ! {
    process::exit(code)
}
