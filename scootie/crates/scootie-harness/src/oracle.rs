//! External trace comparison harness for differential testing.
//!
//! Captures a reference observable trace via `SCOOTIE_ORACLE_CMD`, compares it
//! against Scootie's trace for the same scenario, and records the mode plus
//! reference version. The capture command prints `trace.rs` lines on stdout
//! (with an optional trailing `# version <v>` line, or `SCOOTIE_ORACLE_VERSION`).
//! It receives the scenario id in `SCOOTIE_SCENARIO` and a scratch directory in
//! `SCOOTIE_ORACLE_DIR`. When the command or its environment is absent, the run
//! is recorded as **BLOCKED** with its repro command rather than faked.

use std::path::Path;
use std::process::Command;

use crate::trace::Trace;

/// What the environment offers the oracle path right now.
#[derive(Clone, Debug, Default)]
pub struct OracleEnv {
    /// `SCOOTIE_ORACLE_CMD` — the dev-container driver that starts the ephemeral
    /// datastore and the superseded service and prints the trace.
    pub cmd: Option<String>,
    /// `SCOOTIE_ORACLE_VERSION` — names the oracle binary/version in the record.
    pub version: Option<String>,
}

impl OracleEnv {
    pub fn detect() -> OracleEnv {
        OracleEnv {
            cmd: non_empty(std::env::var("SCOOTIE_ORACLE_CMD").ok()),
            version: non_empty(std::env::var("SCOOTIE_ORACLE_VERSION").ok()),
        }
    }

    /// The exact repro for the blocked row: what to set and re-run.
    pub fn repro(&self, scenario_id: &str) -> String {
        format!(
            "SCOOTIE_ORACLE_CMD='<valkey-server + superseded Go service capture>' \
             SCOOTIE_ORACLE_VERSION='<old-service rev>' \
             cargo run -p scootie-harness -- --oracle {scenario_id}\n\
             missing: {}",
            if self.cmd.is_none() {
                "SCOOTIE_ORACLE_CMD"
            } else {
                "oracle environment"
            }
        )
    }
}

/// Run the capture command for a scenario and parse its trace.
pub fn capture(env: &OracleEnv, scenario_id: &str, dir: &Path) -> Result<Trace, String> {
    let cmd = env
        .cmd
        .as_deref()
        .ok_or_else(|| format!("oracle capture command absent ({})", env.repro(scenario_id)))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("SCOOTIE_SCENARIO", scenario_id)
        .env("SCOOTIE_ORACLE_DIR", dir)
        .output()
        .map_err(|e| format!("spawning oracle capture: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "oracle capture exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Trace::parse_lines(&String::from_utf8_lossy(&out.stdout))
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.trim().is_empty())
}
