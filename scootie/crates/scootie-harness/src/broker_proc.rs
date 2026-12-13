//! Spawning the **real** process under test.
//!
//! The unit under test is the shipped `scootie-broker` binary — for the settings
//! capability that is the whole owner, so no second bus and no mock is
//! involved. The harness locates the binary the workspace built, starts it with
//! a private socket and settings file, and connects the same `scootie_bus` client
//! a service ships.
//!
//! Named ceiling: readiness is polled on real time (a process needs wall time to
//! bind). That is setup, not an assertion — no scenario assertion sleeps.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use scootie_bus::client::Client;

/// Locate the built `scootie-broker` binary.
///
/// Order: `SCOOTIE_BROKER_BIN`; then a sibling of the running executable (which
/// cargo places in `target/<profile>/`); then the workspace `target` dir. Fails
/// with the repro rather than falling back to an in-process broker, so a missing
/// binary can never be mistaken for a pass.
pub fn broker_binary(override_bin: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = override_bin {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("--broker-bin {} is not a file", p.display()));
    }
    if let Some(p) = std::env::var_os("SCOOTIE_BROKER_BIN") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("SCOOTIE_BROKER_BIN={} is not a file", p.display()));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        // target/<profile>/deps/<test> or target/<profile>/<bin>
        if let Some(profile_dir) = exe.parent().and_then(|p| p.parent()) {
            for prof in ["debug", "release"] {
                candidates.push(profile_dir.join(prof).join("scootie-broker"));
            }
            candidates.push(profile_dir.join("scootie-broker"));
        }
    }
    // Workspace target dir, from this crate's manifest dir: crates/scootie-harness.
    let mut ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    ws.pop(); // crates
    ws.pop(); // scootie (workspace root)
    for prof in ["debug", "release"] {
        candidates.push(ws.join("target").join(prof).join("scootie-broker"));
    }

    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(format!(
        "scootie-broker binary not found (looked in: {}).\n\
         repro: cargo build --workspace   # builds scootie-broker into target/debug\n\
         (or set SCOOTIE_BROKER_BIN=<path>)",
        candidates
            .iter()
            .map(|c| c.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// A running broker child process. Killed and reaped on drop.
pub struct BrokerProc {
    child: Child,
    socket: PathBuf,
    settings_file: PathBuf,
    stderr_file: PathBuf,
}

impl BrokerProc {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn settings_file(&self) -> &Path {
        &self.settings_file
    }

    /// Start the real broker with `settings_toml` as `/data/settings.toml`.
    ///
    /// The broker's stderr is captured to `<dir>/broker.stderr` (not `/dev/null`)
    /// so a start-up failure — e.g. `bind` refusing a socket another run already
    /// serves — is observable from the harness instead of a bare timeout.
    pub fn start(bin: &Path, dir: &Path, settings_toml: &str) -> Result<BrokerProc, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let socket = dir.join("bus.sock");
        let settings_file = dir.join("settings.toml");
        let stderr_file = dir.join("broker.stderr");
        // A UDS path is bounded by SUN_LEN (108 bytes incl. NUL on Linux); the
        // broker would otherwise die with a bare "path must be shorter than
        // SUN_LEN" long after the real (path-layout) mistake.
        if socket.as_os_str().len() >= 108 {
            return Err(format!(
                "socket path too long for a unix socket ({} bytes, max 107): {} — \
                 use a shorter --base-dir",
                socket.as_os_str().len(),
                socket.display()
            ));
        }
        std::fs::write(&settings_file, settings_toml)
            .map_err(|e| format!("write {}: {e}", settings_file.display()))?;
        let stderr = std::fs::File::create(&stderr_file)
            .map_err(|e| format!("create {}: {e}", stderr_file.display()))?;
        let child = Command::new(bin)
            .arg("--socket")
            .arg(&socket)
            .arg("--settings-file")
            .arg(&settings_file)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .map_err(|e| format!("spawning {}: {e}", bin.display()))?;
        Ok(BrokerProc {
            child,
            socket,
            settings_file,
            stderr_file,
        })
    }

    /// The readiness handshake: wait until the broker *answers* on its socket.
    /// The socket is bound only *after* the settings capability is seeded, so a
    /// successful connect is the settings state-ready barrier observed from outside.
    /// A broker that died during start-up is reported immediately with its own
    /// stderr, never as a silent timeout.
    pub fn connect(&mut self, deadline: Duration) -> Result<Client, String> {
        let end = Instant::now() + deadline;
        loop {
            match Client::connect(&self.socket) {
                Ok(mut c) => {
                    // Harness scenarios run under heavy parallel `cargo test`
                    // CPU/scheduling contention on CI runners (settings
                    // `fsync()` now runs off the broker reactor thread, but
                    // durable writes and slow CI runners can still exceed the
                    // 250 ms production default).
                    c.set_io_timeout(Duration::from_secs(2));
                    return Ok(c);
                }
                Err(e) => {
                    if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
                        return Err(format!(
                            "broker exited during start-up ({status}) before accepting on {}: \
                             {e}{}",
                            self.socket.display(),
                            self.stderr_tail()
                        ));
                    }
                    if Instant::now() >= end {
                        return Err(format!(
                            "broker never accepted on {} within {:?}: {e}{}",
                            self.socket.display(),
                            deadline,
                            self.stderr_tail()
                        ));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The broker's captured stderr, as a `: <text>` suffix (empty when silent).
    fn stderr_tail(&self) -> String {
        match std::fs::read_to_string(&self.stderr_file) {
            Ok(s) if !s.trim().is_empty() => format!(": {}", s.trim().replace('\n', " | ")),
            _ => String::new(),
        }
    }
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
