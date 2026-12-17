//! CLI parsing and applet entry point.

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::engine::Engine;
use crate::server;

pub const USAGE: &str = "\
scootie-router — offline scooter router

USAGE:
  scootie-router serve --pack PATH [--listen 127.0.0.1:8002] [--layers DIR] [--manifest PATH]
  scootie-router check --pack PATH [--layers DIR] [--manifest PATH]
  scootie-router bench --pack PATH [--layers DIR] [--manifest PATH] [--pairs FILE]
  scootie-router --help

OPTIONS:
  --pack PATH       Base routing pack (.pack)
  --layers DIR      Directory with at most one active direct base->target .srdelta overlay
  --manifest PATH   Pack manifest for root/count verification
  --listen ADDR     HTTP listen address for serve (default 127.0.0.1:8002)
  --pairs FILE      bench: lines with lat1 lon1 lat2 lon2 (comma/space separated)
  -h, --help        Show this help
";

struct Cli {
    command: String,
    listen: String,
    pack: Option<PathBuf>,
    layers: Option<PathBuf>,
    manifest: Option<PathBuf>,
    pairs: Option<PathBuf>,
    help: bool,
}

fn parse_cli(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        command: String::new(),
        listen: "127.0.0.1:8002".to_string(),
        pack: None,
        layers: None,
        manifest: None,
        pairs: None,
        help: false,
    };
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v.to_string())));
        let mut take_value = |name: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                Ok(v)
            } else {
                iter.next()
                    .cloned()
                    .ok_or_else(|| format!("{name} requires a value"))
            }
        };
        match flag {
            "-h" | "--help" | "help" => cli.help = true,
            "--listen" => cli.listen = take_value("--listen")?,
            "--pack" => cli.pack = Some(PathBuf::from(take_value("--pack")?)),
            "--layers" => cli.layers = Some(PathBuf::from(take_value("--layers")?)),
            "--manifest" => cli.manifest = Some(PathBuf::from(take_value("--manifest")?)),
            "--pairs" => cli.pairs = Some(PathBuf::from(take_value("--pairs")?)),
            "--log-level" | "--log" | "-l" => {
                // Normally consumed by scootie_log::init_cli; tolerate here.
                let _ = take_value(flag)?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}"));
            }
            other => {
                if cli.command.is_empty() {
                    cli.command = other.to_string();
                } else {
                    return Err(format!("unexpected argument {other}"));
                }
            }
        }
    }
    Ok(cli)
}

fn load_engine(cli: &Cli) -> Result<Engine, String> {
    let pack = cli
        .pack
        .as_ref()
        .ok_or_else(|| "--pack PATH is required".to_string())?;
    log::info!("loading router pack {}", pack.display());
    Engine::load(pack, cli.layers.as_deref(), cli.manifest.as_deref())
}

fn cmd_check(cli: &Cli) -> i32 {
    match load_engine(cli) {
        Ok(engine) => {
            println!("ok {}", engine.stats_string());
            log::info!("pack check passed: {}", engine.stats_string());
            0
        }
        Err(err) => {
            eprintln!("scootie-router: {err}");
            log::error!("{err}");
            1
        }
    }
}

fn cmd_serve(cli: &Cli) -> i32 {
    let engine = match load_engine(cli) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("scootie-router: {err}");
            log::error!("{err}");
            return 1;
        }
    };
    let listener = match TcpListener::bind(&cli.listen) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("scootie-router: cannot bind {}: {err}", cli.listen);
            log::error!("cannot bind {}: {err}", cli.listen);
            return 1;
        }
    };
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| cli.listen.clone());
    println!("listening on http://{local}");
    log::info!(
        "scootie-router listening on http://{local} ({})",
        engine.stats_string()
    );
    match server::serve(listener, Arc::new(engine), Arc::new(AtomicBool::new(false))) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("scootie-router: server error: {err}");
            log::error!("server error: {err}");
            1
        }
    }
}

fn parse_pair_line(line: &str) -> Result<Option<(f64, f64, f64, f64)>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_digit() || c == '.' || c == '-' || c == '+' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let nums: Vec<f64> = cleaned
        .split_whitespace()
        .map(|s| s.parse::<f64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid number in pair line {line:?}: {e}"))?;
    if nums.len() != 4 {
        return Err(format!(
            "pair line must contain four numbers (lat1 lon1 lat2 lon2): {line:?}"
        ));
    }
    Ok(Some((nums[0], nums[1], nums[2], nums[3])))
}

fn route_request_value(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> Value {
    json!({
        "costing": "motor_scooter",
        "costing_options": { "motor_scooter": { "avoid_bad_surfaces": 0.5 } },
        "locations": [
            { "lat": lat1, "lon": lon1, "radius": 50 },
            { "lat": lat2, "lon": lon2, "radius": 150, "type": "break" }
        ],
        "units": "kilometers",
        "language": "en-US",
        "shape_format": "polyline6"
    })
}

fn cmd_bench(cli: &Cli) -> i32 {
    let start = Instant::now();
    let engine = match load_engine(cli) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("scootie-router: {err}");
            log::error!("{err}");
            return 1;
        }
    };
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    println!("loaded {} in {load_ms:.1} ms", engine.stats_string());
    let Some(pairs_path) = &cli.pairs else {
        return 0;
    };
    let text = match fs::read_to_string(pairs_path) {
        Ok(t) => t,
        Err(err) => {
            eprintln!(
                "scootie-router: cannot read pairs file {}: {err}",
                pairs_path.display()
            );
            return 1;
        }
    };
    let mut total = 0usize;
    let mut ok = 0usize;
    let mut total_route_ms = 0.0f64;
    let mut total_length = 0.0f64;
    for (line_no, line) in text.lines().enumerate() {
        let pair = match parse_pair_line(line) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(err) => {
                eprintln!("pairs line {}: {err}", line_no + 1);
                return 1;
            }
        };
        total += 1;
        let req = route_request_value(pair.0, pair.1, pair.2, pair.3);
        let t0 = Instant::now();
        match engine.route_json(&req) {
            Ok(value) => {
                total_route_ms += t0.elapsed().as_secs_f64() * 1000.0;
                if let Some(len) = value
                    .pointer("/trip/legs/0/summary/length")
                    .and_then(Value::as_f64)
                {
                    total_length += len;
                }
                ok += 1;
            }
            Err(err) => {
                eprintln!("pair {} failed: {}", line_no + 1, err.message);
            }
        }
    }
    if total > 0 {
        println!(
            "routed {ok}/{total} pairs, avg {:.2} ms, total distance {:.3} km",
            total_route_ms / ok.max(1) as f64,
            total_length
        );
    }
    if ok == total {
        0
    } else {
        1
    }
}

pub fn run(args: Vec<String>) -> i32 {
    // Applet argv keeps the program name at index 0, but tolerate callers that
    // pass only command arguments (including bare `--help`).
    let normalized: Vec<String> = match args.first() {
        Some(first)
            if !first.starts_with('-')
                && !matches!(first.as_str(), "serve" | "check" | "bench" | "help") =>
        {
            args.iter().skip(1).cloned().collect()
        }
        _ => args.clone(),
    };
    let cli = match parse_cli(&normalized) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("scootie-router: {err}\n\n{USAGE}");
            return 2;
        }
    };
    if cli.help {
        println!("{USAGE}");
        return 0;
    }
    match cli.command.as_str() {
        "serve" => {
            if cli.pack.is_none() {
                eprintln!("scootie-router: serve requires --pack PATH\n\n{USAGE}");
                return 2;
            }
            cmd_serve(&cli)
        }
        "check" => {
            if cli.pack.is_none() {
                eprintln!("scootie-router: check requires --pack PATH\n\n{USAGE}");
                return 2;
            }
            cmd_check(&cli)
        }
        "bench" => {
            if cli.pack.is_none() {
                eprintln!("scootie-router: bench requires --pack PATH\n\n{USAGE}");
                return 2;
            }
            cmd_bench(&cli)
        }
        "" => {
            eprintln!("{USAGE}");
            2
        }
        other => {
            eprintln!("scootie-router: unknown command {other}\n\n{USAGE}");
            2
        }
    }
}
