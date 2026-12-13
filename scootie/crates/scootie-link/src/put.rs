//! `put` — pushing a file to the other board over SSH.
//!
//! Transfers artifacts and map tiles over SSH rather than running an HTTP file
//! server on the vehicle. To stay safe over a link that can drop mid-stream:
//!
//! 1. `cat` on the far side exits 0 even when the stream was cut short, so the
//!    byte count is compared **on the far side** before the file is moved into
//!    place — a truncated artifact never lands under its real name;
//! 2. the partial file is written as `<dst>.part` and only `mv`d once its size
//!    checks out, so a reader never sees a half-written file;
//! 3. a failed attempt is cleaned up and retried (three tries).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::tools::Tools;

/// Dropbear `dbclient` flags:
/// - `-y -y`: accept host keys without interactive prompt;
/// - `-K 10`: send SSH keepalives every 10 s;
/// - `-I 30`: disconnect after 30 s of idle transport.
const SSH_FLAGS: [&str; 6] = ["-y", "-y", "-K", "10", "-I", "30"];

/// Default per-command deadline for each SSH transfer step.
pub const DEFAULT_SSH_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Put {
    pub host: String,
    pub src: PathBuf,
    pub dst: String,
    pub tries: u32,
}

impl Put {
    /// Exit status: 0 when the file is in place, 1 when every attempt failed.
    pub fn run(&self, tools: &Tools, quiet: bool) -> i32 {
        self.run_with_timeout(tools, quiet, DEFAULT_SSH_TIMEOUT)
    }

    /// Like [`Put::run`], bounding each SSH subprocess to `timeout`.
    pub fn run_with_timeout(&self, tools: &Tools, quiet: bool, timeout: Duration) -> i32 {
        if check_remote_path(&self.dst).is_err() {
            log::warn!(
                "file transfer refused: remote path is empty or contains forbidden characters"
            );
            return 2;
        }
        let size = match std::fs::metadata(&self.src) {
            Ok(m) => m.len(),
            Err(e) => {
                log::error!("cannot read file-transfer source: {e}");
                return 2;
            }
        };

        for attempt in 1..=self.tries.max(1) {
            if self.attempt(tools, size, timeout) {
                return 0;
            }
            // Leave nothing behind for the far side to trip over on the retry.
            let _ = self.ssh(tools, &format!("rm -f '{}'", part(&self.dst)), timeout);
            if !quiet {
                log::warn!("file transfer attempt {attempt}/{} failed", self.tries);
            }
        }
        1
    }

    /// One `dbc_put` attempt: stream with progress-based stall timeout, verify far-side size, move.
    fn attempt(&self, tools: &Tools, size: u64, timeout: Duration) -> bool {
        let sent = self.ssh_stream_file(tools, &format!("cat > '{}'", part(&self.dst)), timeout);
        sent && self.ssh(tools, &verify_and_move(&self.dst, size), timeout)
    }

    fn ssh(&self, tools: &Tools, remote: &str, timeout: Duration) -> bool {
        self.ssh_with_stdin(tools, remote, Stdio::null(), timeout)
    }

    /// Stream `self.src` into `ssh` stdin, killing the child only if no write
    /// progress occurs for `timeout` (so large transfers making steady progress
    /// are never cut off by a fixed total cap).
    fn ssh_stream_file(&self, tools: &Tools, remote: &str, timeout: Duration) -> bool {
        let mut src = match std::fs::File::open(&self.src) {
            Ok(f) => f,
            Err(e) => {
                log::error!("cannot read file-transfer source: {e}");
                return false;
            }
        };
        let mut cmd = Command::new(tools.resolve("ssh"));
        cmd.args(SSH_FLAGS)
            .arg(&self.host)
            .arg(remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        if std::env::var_os("DROPBEAR_PASSWORD").is_none() {
            cmd.env("DROPBEAR_PASSWORD", "");
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                log::error!("cannot launch SSH file transfer: {e}");
                return false;
            }
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let started = Instant::now();
        let last_progress_ms = Arc::new(AtomicU64::new(0));
        let feeder_progress = Arc::clone(&last_progress_ms);
        let feeder = std::thread::spawn(move || -> bool {
            let mut buf = [0u8; 32 * 1024];
            loop {
                match src.read(&mut buf) {
                    Ok(0) => {
                        let _ = stdin.flush();
                        return true;
                    }
                    Ok(n) => {
                        if stdin.write_all(&buf[..n]).is_err() {
                            return false;
                        }
                        feeder_progress
                            .store(started.elapsed().as_millis() as u64, Ordering::Release);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return false,
                }
            }
        });

        let stall_ms = timeout.as_millis().max(1) as u64;
        let ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let last = last_progress_ms.load(Ordering::Acquire);
                    if elapsed_ms.saturating_sub(last) >= stall_ms {
                        log::warn!(
                            "SSH file transfer stalled for {} ms; killing child",
                            timeout.as_millis()
                        );
                        let _ = child.kill();
                        let _ = child.wait();
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    log::error!("SSH file transfer wait failed: {e}");
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        let fed_ok = feeder.join().unwrap_or(false);
        ok && fed_ok
    }

    fn ssh_with_stdin(&self, tools: &Tools, remote: &str, stdin: Stdio, timeout: Duration) -> bool {
        let mut cmd = Command::new(tools.resolve("ssh"));
        cmd.args(SSH_FLAGS)
            .arg(&self.host)
            .arg(remote)
            .stdin(stdin)
            .stdout(Stdio::null());
        // Supply an explicit empty password to Dropbear's dbclient so it never
        // falls back to getpass() on stdin when run without a TTY under s6.
        if std::env::var_os("DROPBEAR_PASSWORD").is_none() {
            cmd.env("DROPBEAR_PASSWORD", "");
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                log::error!("cannot launch SSH file transfer: {e}");
                return false;
            }
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        log::warn!(
                            "SSH file transfer timed out after {} ms; killing child",
                            timeout.as_millis()
                        );
                        let _ = child.kill();
                        let _ = child.wait();
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    log::error!("SSH file transfer wait failed: {e}");
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
}

fn part(dst: &str) -> String {
    format!("{dst}.part")
}

/// The far-side check: the count is taken where the bytes landed, not where
/// they were read.
pub fn verify_and_move(dst: &str, size: u64) -> String {
    format!(
        "[ \"$(wc -c < '{}')\" -eq {size} ] && mv '{}' '{dst}'",
        part(dst),
        part(dst)
    )
}

/// The destination is pasted into a remote shell command, so it is a trust
/// boundary: a quote or a newline there would be command injection on the other
/// board. Every caller here passes a fixed path, which is exactly why the check
/// belongs here and not at the call sites.
fn check_remote_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("an empty remote path".into());
    }
    if path.contains('\'') || path.contains('\n') || path.contains('\r') {
        return Err(format!(
            "remote path {path:?}: quotes and newlines are not allowed"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/put.rs"]
mod tests;
