//! Invoking the link's external tools (`ip`, `udhcpd`, `iptables-restore`,
//! `ip6tables-restore`, `s6-svc`, `s6-svstat`, `wg`, `wg-quick`, `ping`, `ssh`).
//!
//! Callers decide whether a failed tool is fatal: firewall installation must
//! succeed before forwarding is enabled. Tests can point the process at a
//! directory of stub tools (`--tools DIR`) to isolate external commands.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

/// Tool resolution for one process.
pub struct Tools {
    prefix: Option<PathBuf>,
}

impl Tools {
    pub fn new(prefix: Option<PathBuf>) -> Tools {
        Tools { prefix }
    }

    /// An explicit tool directory is authoritative, including missing tools.
    /// A partial harness fixture must never execute a host networking command.
    pub fn resolve(&self, name: &str) -> PathBuf {
        if let Some(p) = &self.prefix {
            return p.join(name);
        }
        PathBuf::from(name)
    }

    fn command(&self, name: &str, args: &[String]) -> Command {
        let mut c = Command::new(self.resolve(name));
        c.args(args);
        c
    }

    /// Run a tool, wait for it, and report whether it exited 0. A tool that is
    /// absent or fails is not an error for the boot step; it is reported and
    /// the step continues.
    pub fn call(&self, name: &str, args: &[String]) -> bool {
        match self.command(name, args).status() {
            Ok(s) => {
                if !s.success() {
                    log::debug!("tool {name} exited {s}");
                }
                s.success()
            }
            Err(e) => {
                log::warn!("scootie-link: {name} {}: {e}", args.join(" "));
                false
            }
        }
    }

    /// Feed a small complete configuration on stdin, without a shell or a
    /// writable rootfs file. Failure is returned to the boot dependency gate.
    pub fn call_input(&self, name: &str, args: &[String], input: &str) -> bool {
        let result = (|| -> std::io::Result<bool> {
            let mut child = self.command(name, args).stdin(Stdio::piped()).spawn()?;
            let Some(mut stdin) = child.stdin.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(false);
            };
            let write = stdin.write_all(input.as_bytes());
            drop(stdin);
            let status = child.wait()?;
            Ok(write.is_ok() && status.success())
        })();
        match result {
            Ok(ok) => ok,
            Err(e) => {
                log::warn!("scootie-link: {name}: {e}");
                false
            }
        }
    }

    /// Run a tool and return its stdout when it exits 0, `None` otherwise
    /// (absent tool, or a non-zero exit). Used for probes whose output is the
    /// answer rather than exit status (e.g. `wg show interfaces`).
    pub fn capture(&self, name: &str, args: &[String]) -> Option<String> {
        let out = self.command(name, args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Run a tool as a child that outlives the call (the DHCP server).
    pub fn spawn(&self, name: &str, args: &[String]) -> std::io::Result<Child> {
        self.command(name, args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
}

/// `ip <args>` as a `Vec<String>` for [`Tools::call`].
pub fn ip(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
#[path = "../tests/unit/tools.rs"]
mod tests;

/// The `--tools`/`--sysroot` pair every subcommand takes.
#[derive(Debug)]
pub struct Paths {
    pub tools: Option<PathBuf>,
    pub sysroot: PathBuf,
}

impl Paths {
    pub fn new(tools: Option<PathBuf>, sysroot: PathBuf) -> Paths {
        Paths { tools, sysroot }
    }

    /// A path inside the (possibly redirected) root filesystem.
    pub fn root(&self, p: &str) -> PathBuf {
        self.sysroot.join(p.trim_start_matches('/'))
    }

    pub fn exists(&self, p: &str) -> bool {
        self.root(p).exists()
    }

    /// Write a sysctl-style file under the root; absence is not an error.
    pub fn write(&self, p: &str, value: &str) -> bool {
        std::fs::write(self.root(p), value).is_ok()
    }
}

/// A PPP hook parameter: the environment variable when set, else the positional
/// fallback (`PPP_IFACE`/`$1`, `PPP_LOCAL`/`$4`, `PPP_REMOTE`/`$5`).
pub fn ppp_param(name: &str, positional: Option<&String>) -> String {
    let v = std::env::var(name).unwrap_or_default();
    let v = v.trim();
    if v.is_empty() {
        positional.cloned().unwrap_or_default()
    } else {
        v.to_string()
    }
}
