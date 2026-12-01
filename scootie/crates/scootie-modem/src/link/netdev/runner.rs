//! Process and filesystem seams for [`super::Netdev`].
//!
//! The netdev layer never goes through a shell: every command is an argv
//! vector, so an interface name or an address can never become a second
//! command. The filesystem is behind [`Fs`] with an injected root, which lets
//! the resolver handling run against a temporary directory instead of `/`.

use std::io;
use std::path::PathBuf;
use std::process::Command;

use crate::device::ModemError;

/// The result of one argv command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    /// Process exit status; `-1` when the process died from a signal.
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn ok(stdout: impl Into<String>) -> CommandOutput {
        CommandOutput {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn failed(status: i32, stderr: impl Into<String>) -> CommandOutput {
        CommandOutput {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Runs one argv command. The only seam between the netdev layer and the
/// system, so tests script exact argv sequences and outputs.
pub trait Runner {
    fn run(&mut self, argv: &[&str]) -> Result<CommandOutput, ModemError>;
}

/// The real process runner: argv only, never a shell.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&mut self, argv: &[&str]) -> Result<CommandOutput, ModemError> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| ModemError::Io("empty argv".to_string()))?;
        let out = Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| ModemError::Io(format!("{prog}: {e}")))?;
        Ok(CommandOutput {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
        })
    }
}

/// Absolute-path file operations, rooted at an injected directory.
///
/// Paths are given as the absolute paths the netdev layer means
/// (`/run/resolv.conf`); an implementation prefixes its root, so
/// the root `/` is the real system and a temporary directory is a test.
pub trait Fs {
    /// Writes `contents`, creating parent directories. Replaces any file.
    fn write(&mut self, path: &str, contents: &str) -> io::Result<()>;
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    fn remove_file(&mut self, path: &str) -> io::Result<()>;
    /// Creates `link` pointing at `target`; `target` is stored verbatim.
    fn symlink(&mut self, target: &str, link: &str) -> io::Result<()>;
    /// The target of a symlink; `None` when the link does not exist.
    fn link_target(&mut self, link: &str) -> io::Result<Option<PathBuf>>;
    fn is_regular_file(&mut self, path: &str) -> bool;
}

/// The real filesystem below `root`.
#[derive(Clone, Debug)]
pub struct RealFs {
    root: PathBuf,
}

impl RealFs {
    pub fn new(root: impl Into<PathBuf>) -> RealFs {
        RealFs { root: root.into() }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        self.root.join(path.strip_prefix('/').unwrap_or(path))
    }
}

impl Fs for RealFs {
    fn write(&mut self, path: &str, contents: &str) -> io::Result<()> {
        let p = self.resolve(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, contents)
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(self.resolve(from), self.resolve(to))
    }

    fn remove_file(&mut self, path: &str) -> io::Result<()> {
        std::fs::remove_file(self.resolve(path))
    }

    fn symlink(&mut self, target: &str, link: &str) -> io::Result<()> {
        let p = self.resolve(link);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(target, p)
    }

    fn link_target(&mut self, link: &str) -> io::Result<Option<PathBuf>> {
        match std::fs::read_link(self.resolve(link)) {
            Ok(target) => Ok(Some(target)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn is_regular_file(&mut self, path: &str) -> bool {
        std::fs::symlink_metadata(self.resolve(path))
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/link/netdev/runner.rs"]
mod tests;
