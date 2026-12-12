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

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::tools::Tools;

/// `ssh -y -y` — dropbear rejects `-y` outright, so `scp` is the one transport
/// that would still abort on a changed host key. This is the flag pair the
/// trampoline uses for that reason.
const SSH_FLAGS: [&str; 2] = ["-y", "-y"];

pub struct Put {
    pub host: String,
    pub src: PathBuf,
    pub dst: String,
    pub tries: u32,
}

impl Put {
    /// Exit status: 0 when the file is in place, 1 when every attempt failed.
    pub fn run(&self, tools: &Tools, quiet: bool) -> i32 {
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
            if self.attempt(tools, size) {
                return 0;
            }
            // Leave nothing behind for the far side to trip over on the retry.
            let _ = self.ssh(tools, &format!("rm -f '{}'", part(&self.dst)));
            if !quiet {
                log::warn!("file transfer attempt {attempt}/{} failed", self.tries);
            }
        }
        1
    }

    /// One `dbc_put` attempt: stream, verify the far-side size, move into place.
    fn attempt(&self, tools: &Tools, size: u64) -> bool {
        let stream = match std::fs::File::open(&self.src) {
            Ok(f) => f,
            Err(e) => {
                log::error!("cannot read file-transfer source: {e}");
                return false;
            }
        };
        let sent = self.ssh_with_stdin(
            tools,
            &format!("cat > '{}'", part(&self.dst)),
            Stdio::from(stream),
        );
        sent && self.ssh(tools, &verify_and_move(&self.dst, size))
    }

    fn ssh(&self, tools: &Tools, remote: &str) -> bool {
        self.ssh_with_stdin(tools, remote, Stdio::null())
    }

    fn ssh_with_stdin(&self, tools: &Tools, remote: &str, stdin: Stdio) -> bool {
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
        match cmd.status() {
            Ok(s) => s.success(),
            Err(e) => {
                log::error!("cannot launch SSH file transfer: {e}");
                false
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
