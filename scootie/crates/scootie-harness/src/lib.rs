//! `scootie-harness` — the behaviour-scenario harness.
//!
//! Pick a scenario id from the behaviour corpus, run it against a **real
//! process** over the typed bus, and get a comparable observable trace plus a
//! verdict that fails on a violated expectation. Nothing here mocks the system
//! under test: the hardware sits behind the [`devices::Devices`] facade, the
//! service is the shipped `scootie-broker` binary, and time is the injected
//! [`clock::Clock`].
//!
//! ```text
//! cargo build --workspace
//! cargo run -p scootie-harness -- --list
//! cargo run -p scootie-harness -- SET-01 SET-02
//! cargo run -p scootie-harness -- --oracle-free SET-02
//! cargo run -p scootie-harness -- --oracle SET-02      # blocked without SCOOTIE_ORACLE_CMD
//! ```

pub mod broker_proc;
pub mod clock;
pub mod devices;
pub mod oracle;
pub mod run;
pub mod scenario;
pub mod scenarios;
pub mod trace;

pub use clock::Clock;
pub use devices::{DeviceAction, Devices};
pub use run::{record_json, record_text, run_scenario, write_records, Mode, Outcome, RunOpts, RunRecord};
pub use scenario::{find, scenarios, Ctx, Fail, Hw, Layer, Scenario};
pub use trace::{Trace, TraceEvent};

/// Default scratch root for runs (`target/scootie-harness` inside the workspace).
/// A *root*: each invocation creates its own [`unique_run_dir`] under it.
pub fn default_base_dir() -> std::path::PathBuf {
    let mut ws = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    ws.pop();
    ws.pop();
    ws.join("target").join("scootie-harness")
}

/// A fresh scratch root under `root`, unique to this invocation.
///
/// Every scenario runs the real `scootie-broker` against `<root>/<id>/bus.sock`,
/// so a *shared* root is a start-up race: two harness processes (parallel unit
/// processes, or a CLI run beside `cargo test`) bind and unlink each other's
/// sockets, and one run's clients end up talking to the other's broker. A
/// per-invocation root also means no socket file (or scenario artifact) can
/// survive from one run into the next.
///
/// The name is deliberately short (`r<pid>-<n>`): a UDS path is bounded by
/// `SUN_LEN`, and this root sits inside the workspace path already.
pub fn unique_run_dir(root: &std::path::Path) -> std::path::PathBuf {
    let _ = std::fs::create_dir_all(root);
    let pid = format!("{:x}", std::process::id());
    for n in 0..u32::MAX {
        let candidate = root.join(format!("r{pid}-{n}"));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Not ours to invent around: hand the path back and let the broker's
            // own bind failure name the problem.
            Err(_) => return candidate,
        }
    }
    unreachable!("u32::MAX run directories in one root")
}
