//! The runner: pick a scenario id, run it against the real process, get a
//! comparable observable trace and a verdict.
//!
//! Two modes, per §2.3:
//!
//! * [`Mode::OracleFree`] — **the default acceptance mode**. No datastore
//!   process, bus only, the Rust unit under test. Every scenario must pass here.
//! * [`Mode::Oracle`] — oracle-assisted: capture the superseded system's trace
//!   for the same scenario and diff it against the oracle-free trace. The record
//!   names the mode and the oracle version, so an oracle-assisted pass is
//!   distinguishable from an oracle-free one.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::broker_proc::{broker_binary, BrokerProc};
use crate::clock::Clock;
use crate::devices::Devices;
use crate::oracle::{self, OracleEnv};
use crate::scenario::{Fail, Layer, Hw, Scenario};
use crate::trace::Trace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    OracleFree,
    Oracle,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::OracleFree => "oracle-free",
            Mode::Oracle => "oracle",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(String),
    /// Could not be exercised in this environment (oracle/hardware/harness
    /// prerequisite absent). Never a pass, never faked.
    Blocked(String),
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed(_) => "failed",
            Outcome::Blocked(_) => "blocked",
        }
    }

    pub fn is_passed(&self) -> bool {
        matches!(self, Outcome::Passed)
    }
}

pub struct RunOpts {
    pub mode: Mode,
    /// Scratch **root** for this invocation: each scenario gets `<root>/<id>/`
    /// (socket + settings + artifacts). Must be unique per running harness
    /// process — [`crate::unique_run_dir`] allocates such a root.
    pub base_dir: PathBuf,
    /// Explicit `scootie-broker` path; `None` = discover it (env, then target/).
    pub broker_bin: Option<PathBuf>,
    pub oracle: OracleEnv,
}

pub struct RunRecord {
    pub scenario: String,
    pub title: String,
    pub mode: Mode,
    pub oracle_version: Option<String>,
    pub layer: Layer,
    pub hw: Hw,
    pub result: Outcome,
    pub steps: Vec<String>,
    pub trace: Trace,
    /// Oracle-assisted only: positional diffs between the captured reference
    /// trace and the port's trace.
    pub parity: Vec<String>,
    pub duration_ms: u128,
}

impl RunRecord {
    fn failed(sc: &Scenario, opts: &RunOpts, msg: impl Into<String>, started: Instant) -> RunRecord {
        RunRecord {
            scenario: sc.id.to_string(),
            title: sc.title.to_string(),
            mode: opts.mode,
            oracle_version: opts.oracle.version.clone(),
            layer: sc.layer,
            hw: sc.hw,
            result: Outcome::Failed(msg.into()),
            steps: Vec::new(),
            trace: Trace::new(),
            parity: Vec::new(),
            duration_ms: started.elapsed().as_millis(),
        }
    }
}

/// Run one scenario end to end. Never panics on a violated expectation; the
/// expectation becomes the record's `Failed` reason.
pub fn run_scenario(sc: &Scenario, opts: &RunOpts) -> RunRecord {
    let started = Instant::now();
    let dir = opts.base_dir.join(sc.id);

    // Oracle-assisted: capture the reference trace first. The environment is the
    // operator's (a dev container); absent ⇒ BLOCKED with its repro, never a
    // silent oracle-free pass pretending to be assisted.
    let mut reference: Option<Trace> = None;
    if opts.mode == Mode::Oracle {
        match oracle::capture(&opts.oracle, sc.id, &dir.join("oracle")) {
            Ok(t) => reference = Some(t),
            Err(why) => {
                let mut rec = RunRecord::failed(sc, opts, why.clone(), started);
                rec.result = Outcome::Blocked(why);
                return rec;
            }
        }
    }

    let bin = match broker_binary(opts.broker_bin.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, opts, e.clone(), started);
            rec.result = Outcome::Blocked(format!("harness setup: {e}"));
            return rec;
        }
    };

    let initial_settings = sc.initial_settings();
    let mut broker = match BrokerProc::start(&bin, &dir, &initial_settings) {
        Ok(b) => b,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, opts, e.clone(), started);
            rec.result = Outcome::Blocked(format!("harness setup: {e}"));
            return rec;
        }
    };

    let client = match broker.connect(std::time::Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, opts, e.clone(), started);
            rec.result = Outcome::Blocked(format!("harness setup: {e}"));
            return rec;
        }
    };

    let clock = Clock::virtual_clock();
    let mut ctx = crate::scenario::Ctx {
        dir: dir.clone(),
        socket: broker.socket().to_path_buf(),
        settings_file: broker.settings_file().to_path_buf(),
        client,
        clock: clock.clone(),
        devices: Devices::scripted(clock),
        trace: Trace::new(),
        steps: Vec::new(),
    };

    let mut result = match (sc.run)(&mut ctx) {
        Ok(()) => Outcome::Passed,
        Err(Fail(msg)) => Outcome::Failed(msg),
    };

    // Device expectations are first-class: a scenario declares them up front and
    // the runner checks them, so a hardware claim cannot be forgotten.
    if result.is_passed() {
        if let Err(unmet) = ctx.devices.verify() {
            result = Outcome::Failed(unmet.join("; "));
        }
    }

    // The port's observable trace, in the same shape the oracle capture emits.
    let mut trace = ctx.trace.clone();
    for a in ctx.devices.recorded() {
        trace.push(crate::trace::TraceEvent::QueuePush {
            queue: format!("hw:{}", a.line),
            payload: format!("{}@{}ms", a.value, a.at_ms),
        });
    }

    let parity = match &reference {
        Some(r) => Trace::diff(r, &trace),
        None => Vec::new(),
    };
    if result.is_passed() && !parity.is_empty() {
        result = Outcome::Failed(format!(
            "oracle parity mismatch ({} event(s)): {}",
            parity.len(),
            parity.join("; ")
        ));
    }

    RunRecord {
        scenario: sc.id.to_string(),
        title: sc.title.to_string(),
        mode: opts.mode,
        oracle_version: opts.oracle.version.clone(),
        layer: sc.layer,
        hw: sc.hw,
        result,
        steps: ctx.steps,
        trace,
        parity,
        duration_ms: started.elapsed().as_millis(),
    }
}

/// Write `records` as one JSON line each (`record_json`) to `path`, creating the
/// parent directory when it does not exist yet.
pub fn write_records(path: &Path, records: &[RunRecord]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut text = String::new();
    for r in records {
        text.push_str(&record_json(r));
        text.push('\n');
    }
    std::fs::write(path, text)
}

/// Human-readable run record. Names the mode, and the oracle version when the
/// run was oracle-assisted.
pub fn record_text(r: &RunRecord) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "scenario {}  [{} {} {}]\n",
        r.scenario,
        r.mode.as_str(),
        r.layer.as_str(),
        r.hw.as_str()
    ));
    out.push_str(&format!("  title: {}\n", r.title));
    if let Some(v) = &r.oracle_version {
        out.push_str(&format!("  oracle-version: {v}\n"));
    }
    if !r.steps.is_empty() {
        out.push_str("  steps:\n");
        for s in &r.steps {
            out.push_str(&format!("    - {s}\n"));
        }
    }
    if !r.trace.is_empty() {
        out.push_str("  trace:\n");
        for e in &r.trace.0 {
            out.push_str(&format!("    {}\n", e.to_line()));
        }
    }
    for d in &r.parity {
        out.push_str(&format!("  parity: {d}\n"));
    }
    out.push_str(&format!("  result: {}\n", r.result.as_str()));
    match &r.result {
        Outcome::Failed(m) | Outcome::Blocked(m) => out.push_str(&format!("  reason: {m}\n")),
        Outcome::Passed => {}
    }
    out.push_str(&format!("  duration: {}ms\n", r.duration_ms));
    out
}

/// Machine-readable one-line JSON record for CI. Hand-rolled (no serde
/// dependency) — the record is flat scalars plus string lists.
pub fn record_json(r: &RunRecord) -> String {
    let mut fields = vec![
        ("scenario", json_str(&r.scenario)),
        ("mode", json_str(r.mode.as_str())),
        ("layer", json_str(r.layer.as_str())),
        ("hw", json_str(r.hw.as_str())),
        ("result", json_str(r.result.as_str())),
        ("oracle_version", json_opt(r.oracle_version.as_deref())),
        ("reason", json_opt(reason(r))),
        ("steps", json_list(&r.steps)),
        ("trace", json_list(&r.trace.0.iter().map(|e| e.to_line()).collect::<Vec<_>>())),
        ("parity", json_list(&r.parity)),
        ("duration_ms", r.duration_ms.to_string()),
    ];
    fields.sort_by(|a, b| a.0.cmp(b.0));
    let body = fields
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

fn reason(r: &RunRecord) -> Option<&str> {
    match &r.result {
        Outcome::Failed(m) | Outcome::Blocked(m) => Some(m),
        Outcome::Passed => None,
    }
}

fn json_opt(v: Option<&str>) -> String {
    v.map(json_str).unwrap_or_else(|| "null".to_string())
}

fn json_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",")
    )
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
