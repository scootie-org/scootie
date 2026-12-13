//! The SWUpdate invocation: collection selection, argv, exit mapping, progress.
//!
//! One install is one `swupdate -i <swu> -e stable,<copy1|copy2> -v -l 4` run
//! into the **inactive** A/B collection with `TMPDIR=/data/ota/tmp` (never
//! tmpfs). The collection comes from the U-Boot environment ([`crate::boot`]);
//! this module never decides which slot is running on its own.
//!
//! The boot environment is flipped by the caller, after it has recorded the
//! pending install and **only** when SWUpdate exited 0 ([`flip_if_success`]).
//! A failed install therefore leaves the boot environment exactly as it was.
//!
//! The process is behind [`Executor`] so the argv, the exit mapping and the
//! success-gated flip are unit-tested with an injected runner rather than
//! requiring `swupdate` on the build host.

use std::path::Path;

use crate::boot::{self, BootEnv, Collection};
use crate::config::Component;

/// The installer binary (the pinned SWUpdate, `CONFIG_DELTA`/`CONFIG_ZSTD`).
pub const PROGRAM: &str = "swupdate";
/// Where SWUpdate's own extraction/scratch lives: on `/data`, never tmpfs.
pub const TMPDIR: &str = "/data/ota/tmp";

/// Where the image bytes for this install come from. The loopback range server
/// owns the fetch; the install only records the source for status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceKind {
    /// Device-initiated HTTPS range fetch (the default).
    #[default]
    Cdn,
    /// A phone's BLE range session (offline path).
    Ble,
    /// The DBC fetching from the MDB's loopback server.
    Peer,
    /// A file already on `/data` (staged `.swu`/`.full.swu`).
    LocalFile,
}

impl SourceKind {
    pub fn wire(self) -> &'static str {
        match self {
            SourceKind::Cdn => "cdn",
            SourceKind::Ble => "ble",
            SourceKind::Peer => "peer",
            SourceKind::LocalFile => "local-file",
        }
    }
}

/// One line of SWUpdate's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phase {
    pub line: String,
}

/// How one install ended. A non-zero exit is a reported outcome, not an error
/// of the seam: the caller maps it to the published OTA error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub exit: i32,
    pub phase_log: Vec<Phase>,
    /// The exact A/B collection `swupdate` wrote, carried forward to
    /// [`flip_if_success`] so there is no TOCTOU re-read of the boot env.
    pub target: Option<Collection>,
}

impl Outcome {
    pub fn succeeded(&self) -> bool {
        self.exit == 0
    }
}

/// Why the install could not be attempted or completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwupdateError {
    /// The active slot could not be read, so the inactive one is unknown.
    BootEnvironment(String),
    /// The `swupdate` binary is not installed (image prerequisite).
    Missing(String),
    /// The process could not be started or waited for.
    Spawn(String),
    /// The exit-0 install landed but the environment flip failed.
    Activate(String),
}

impl std::fmt::Display for SwupdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwupdateError::BootEnvironment(m) => write!(f, "read the boot environment: {m}"),
            SwupdateError::Missing(m) => write!(f, "{m}"),
            SwupdateError::Spawn(m) => write!(f, "start swupdate: {m}"),
            SwupdateError::Activate(m) => write!(f, "flip the boot environment: {m}"),
        }
    }
}

impl std::error::Error for SwupdateError {}

/// The software set the published `sw-description` nests its A/B copies under.
/// `-e` is a two-level selector, `<set>,<running mode>`; the publisher emits
/// `stable: { copy1: … copy2: … }`, so the mode is the collection and this is
/// the set. Both sides must name the same set.
pub const SOFTWARE_SET: &str = "stable";

/// The exact argv of one install (no program name: [`Executor`] adds it).
///
/// No `-n`: in SWUpdate 2026.05.2 that is `--dry-run` ("run SWUpdate without
/// installing the software"), which is what a previous argv asked for — every
/// install was a simulation that exited before the delta handler wrote or
/// fetched anything. `-v` is deliberate: it puts the handler's own diagnostics
/// on stderr, which is captured into the failure message.
pub fn argv(swu: &Path, collection: Collection) -> Vec<String> {
    vec![
        "-i".to_string(),
        swu.display().to_string(),
        "-e".to_string(),
        format!("{SOFTWARE_SET},{}", collection.wire()),
        "-v".to_string(),
        // Debug level: ERROR lines are unaffected, and the delta handler's
        // own diagnostics become visible when an install fails.
        "-l".to_string(),
        "4".to_string(),
    ]
}

/// The child's environment: SWUpdate's scratch stays on `/data`.
pub fn environment() -> Vec<(String, String)> {
    vec![("TMPDIR".to_string(), TMPDIR.to_string())]
}

/// What the child wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The process seam: one command, one result. Injected so the argv and the
/// exit mapping are provable without the (absent) installer binary.
pub trait Executor {
    fn exec(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
    ) -> Result<ExecOutput, SwupdateError>;
}

/// [`Executor`] over the real `swupdate` process.
pub struct Process;

/// Maximum bytes of diagnostic lines read back into memory from `swupdate.log`.
const MAX_LOG_DIAG_BYTES: usize = 32 * 1024;
const MAX_INTERESTING_LINES: usize = 64;
const MAX_TAIL_LINES: usize = 32;

fn is_interesting_swupdate_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    !lower.contains("get_total_size")
        && (lower.contains("error")
            || lower.contains("warn")
            || lower.contains("fail")
            || lower.contains("copying chunk")
            || lower.contains("no swupdate")
            || lower.contains("delta")
            || lower.contains("hash")
            || lower.contains("seek")
            || lower.contains("download")
            || lower.contains("source index")
            || lower.contains("reused")
            || lower.contains("downloaded"))
}

/// Read a bounded diagnostic summary from `log_path` without loading a
/// multi-megabyte `-v -l 4` log into RAM.
pub fn read_bounded_log(log_path: &Path) -> String {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader};

    let Ok(file) = std::fs::File::open(log_path) else {
        return String::new();
    };
    let mut reader = BufReader::new(file);
    let mut interesting: VecDeque<String> = VecDeque::with_capacity(MAX_INTERESTING_LINES);
    let mut tail: VecDeque<String> = VecDeque::with_capacity(MAX_TAIL_LINES);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&raw);
                for seg in text.split(['\n', '\r']) {
                    let line = seg.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let owned = if line.len() > 512 {
                        let mut end = 512;
                        while !line.is_char_boundary(end) {
                            end -= 1;
                        }
                        line[..end].to_string()
                    } else {
                        line.to_string()
                    };
                    if is_interesting_swupdate_line(&owned) {
                        if interesting.len() >= MAX_INTERESTING_LINES {
                            interesting.pop_front();
                        }
                        interesting.push_back(owned.clone());
                    }
                    if tail.len() >= MAX_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(owned);
                }
            }
            Err(_) => break,
        }
    }
    let mut out = String::new();
    for line in interesting.into_iter().chain(tail) {
        if out.len() + line.len() + 1 > MAX_LOG_DIAG_BYTES {
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Spawn `program` with stdout and stderr streamed directly into `log_path` on
/// `/data`, avoiding buffering megabytes of `-v -l 4` output in RAM inside the
/// service cgroup.
pub fn exec_to_log(
    program: &str,
    argv: &[String],
    env: &[(String, String)],
    log_path: &Path,
) -> Result<ExecOutput, SwupdateError> {
    use std::process::{Command, Stdio};

    if let Some(dir) = log_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let log_file = std::fs::File::create(log_path)
        .map_err(|e| SwupdateError::Spawn(format!("create {}: {e}", log_path.display())))?;
    let stderr_file = log_file
        .try_clone()
        .map_err(|e| SwupdateError::Spawn(format!("clone {}: {e}", log_path.display())))?;

    let status = Command::new(program)
        .args(argv)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr_file))
        .status()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SwupdateError::Missing(format!(
                    "{program}: binary not installed (image prerequisite)"
                ))
            } else {
                SwupdateError::Spawn(e.to_string())
            }
        })?;

    let summary = read_bounded_log(log_path);
    Ok(ExecOutput {
        exit: status.code().unwrap_or(-1),
        stdout: summary,
        stderr: String::new(),
    })
}

impl Executor for Process {
    fn exec(
        &mut self,
        argv: &[String],
        env: &[(String, String)],
    ) -> Result<ExecOutput, SwupdateError> {
        // Stream the installer's whole output directly to `/data/ota/tmp/swupdate.log`
        // (never tmpfs, never buffered in RAM inside our cgroup).
        let log_path = Path::new(TMPDIR).join("swupdate.log");
        exec_to_log(PROGRAM, argv, env, &log_path)
    }
}

/// Run one install into the inactive collection with an injected process and
/// boot environment (the unit-test seam).
pub fn run(
    exec: &mut dyn Executor,
    boot_env: &mut dyn BootEnv,
    swu: &Path,
    component: Component,
    source: SourceKind,
) -> Result<Outcome, SwupdateError> {
    let collection = boot::inactive_collection(boot_env)
        .map_err(|e| SwupdateError::BootEnvironment(e.to_string()))?;
    log::info!(
        "OTA {} swupdate install {} into {} (source {})",
        component.wire(),
        swu.display(),
        collection.wire(),
        source.wire()
    );
    let argv = argv(swu, collection);
    let env = environment();
    let out = exec.exec(&argv, &env)?;
    Ok(Outcome {
        exit: out.exit,
        phase_log: parse_phases(&out.stdout, &out.stderr),
        target: Some(collection),
    })
}

/// Flip the boot environment to the exact collection the install wrote, but
/// only after an exit-0 install. Returns whether it flipped.
pub fn flip_if_success(
    outcome: &Outcome,
    boot_env: &mut dyn BootEnv,
) -> Result<bool, SwupdateError> {
    if !outcome.succeeded() {
        return Ok(false);
    }
    let collection = match outcome.target {
        Some(collection) => collection,
        None => boot::inactive_collection(boot_env)
            .map_err(|e| SwupdateError::BootEnvironment(e.to_string()))?,
    };
    boot::activate(boot_env, collection).map_err(|e| SwupdateError::Activate(e.to_string()))?;
    Ok(true)
}

/// Parse SWUpdate's progress output: `\r`-rewritten progress lines and plain
/// log lines both become [`Phase`] entries; no line is invented.
pub fn parse_phases(stdout: &str, stderr: &str) -> Vec<Phase> {
    stdout
        .split(['\n', '\r'])
        .chain(stderr.split(['\n', '\r']))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| Phase {
            line: line.to_string(),
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/unit/swupdate.rs"]
mod tests;
