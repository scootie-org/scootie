//! The runner: pick a scenario id, run it against the real broker process, and
//! collect an observable trace plus a verdict.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::broker_proc::{broker_binary, BrokerProc};
use crate::clock::Clock;
use crate::devices::Devices;
use crate::scenario::{Fail, Hw, Layer, Scenario};
use crate::trace::Trace;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(String),
    /// Could not be exercised in this environment (hardware/harness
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
    /// Scratch **root** for this invocation: each scenario gets a private
    /// directory under `<root>/` (socket + settings + artifacts). Must be
    /// unique per running harness process — [`crate::unique_run_dir`]
    /// allocates such a root.
    pub base_dir: PathBuf,
    /// Explicit `scootie-broker` path; `None` = discover it (env, then target/).
    pub broker_bin: Option<PathBuf>,
}

pub struct RunRecord {
    pub scenario: String,
    pub title: String,
    pub layer: Layer,
    pub hw: Hw,
    pub result: Outcome,
    pub steps: Vec<String>,
    pub trace: Trace,
    pub duration_ms: u128,
}

impl RunRecord {
    fn failed(sc: &Scenario, msg: impl Into<String>, started: Instant) -> RunRecord {
        RunRecord {
            scenario: sc.id.to_string(),
            title: sc.title.to_string(),
            layer: sc.layer,
            hw: sc.hw,
            result: Outcome::Failed(msg.into()),
            steps: Vec::new(),
            trace: Trace::new(),
            duration_ms: started.elapsed().as_millis(),
        }
    }
}

/// Choose a scratch directory under `base_dir` for `id`, falling back to a
/// compact hash when `<base_dir>/<id>/bus.sock` would approach Linux `SUN_LEN`.
fn scenario_dir(base_dir: &Path, id: &str) -> PathBuf {
    let direct = base_dir.join(id);
    if direct.join("bus.sock").as_os_str().len() < 104 {
        return direct;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in id.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    base_dir.join(format!("s{hash:012x}"))
}

/// Run one scenario end to end. Never panics on a violated expectation; the
/// expectation becomes the record's `Failed` reason.
pub fn run_scenario(sc: &Scenario, opts: &RunOpts) -> RunRecord {
    let started = Instant::now();
    let dir = scenario_dir(&opts.base_dir, sc.id);

    let bin = match broker_binary(opts.broker_bin.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, e.clone(), started);
            rec.result = Outcome::Blocked(format!("harness setup: {e}"));
            return rec;
        }
    };

    let initial_settings = sc.initial_settings();
    let mut broker = match BrokerProc::start(&bin, &dir, &initial_settings) {
        Ok(b) => b,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, e.clone(), started);
            rec.result = Outcome::Blocked(format!("harness setup: {e}"));
            return rec;
        }
    };

    let client = match broker.connect(std::time::Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) => {
            let mut rec = RunRecord::failed(sc, e.clone(), started);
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

    let mut trace = ctx.trace.clone();
    for a in ctx.devices.recorded() {
        trace.push(crate::trace::TraceEvent::QueuePush {
            queue: format!("hw:{}", a.line),
            payload: format!("{}@{}ms", a.value, a.at_ms),
        });
    }

    RunRecord {
        scenario: sc.id.to_string(),
        title: sc.title.to_string(),
        layer: sc.layer,
        hw: sc.hw,
        result,
        steps: ctx.steps,
        trace,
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

/// Human-readable run record.
pub fn record_text(r: &RunRecord) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "scenario {}  [{} {}]\n",
        r.scenario,
        r.layer.as_str(),
        r.hw.as_str()
    ));
    out.push_str(&format!("  title: {}\n", r.title));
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
    out.push_str(&format!("  result: {}\n", r.result.as_str()));
    match &r.result {
        Outcome::Failed(m) | Outcome::Blocked(m) => out.push_str(&format!("  reason: {m}\n")),
        Outcome::Passed => {}
    }
    out.push_str(&format!("  duration: {}ms\n", r.duration_ms));
    out
}

/// Machine-readable one-line JSON record for CI.
pub fn record_json(r: &RunRecord) -> String {
    let trace: Vec<String> = r.trace.0.iter().map(|e| e.to_line()).collect();
    serde_json::json!({
        "duration_ms": r.duration_ms,
        "hw": r.hw.as_str(),
        "layer": r.layer.as_str(),
        "reason": reason(r),
        "result": r.result.as_str(),
        "scenario": r.scenario,
        "steps": r.steps,
        "trace": trace,
    })
    .to_string()
}

fn reason(r: &RunRecord) -> Option<&str> {
    match &r.result {
        Outcome::Failed(m) | Outcome::Blocked(m) => Some(m),
        Outcome::Passed => None,
    }
}
