//! The on-target platform backend: kernel suspend through `/sys/power/state`,
//! the s6-linux-init halt/reboot commands in `/sbin`, the cpufreq governor, the
//! tty wakeup lines and the `/data` scheduled-hibernate marker.
//!
//! The suspend path writes directly to `/sys/power/state`; halt and reboot
//! invoke `/sbin/poweroff` and `/sbin/reboot` installed by `s6-linux-init` so
//! shutdown runs the s6 clean-shutdown sequence (`rc.shutdown`).
//!
//! Every filesystem path is resolved through [`under`] so a test can point the
//! backend at a fake root; `PathBuf::join` with an absolute operand would
//! discard the root and silently touch the real `/sys` and `/data`.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::bus::{
    PROC_INTERRUPTS, RTC_IRQ_NAME, SYS_CPU_GOVERNOR, SYS_PM_WAKEUP_IRQ, SYS_RTC_WAKEALARM,
};
use crate::device::{PlatformError, PmDevice, PowerCmd};

/// The kernel suspend entry point. Writing `mem` blocks until the system has
/// suspended and resumed, so the wake reason is fresh when the write returns.
const SYS_POWER_STATE: &str = "/sys/power/state";
/// The value the kernel's `state` file takes for suspend-to-RAM.
const SYS_POWER_MEM: &str = "mem\n";
/// The s6-linux-init commands `scootie-supervisor` installs as alternatives.
const CMD_POWEROFF: &str = "/sbin/poweroff";
const CMD_REBOOT: &str = "/sbin/reboot";
/// The wakeup line knob (`sys/class/tty/<tty>/power/wakeup`).
const TTY_WAKEUP: &str = "enabled";

/// Resolve an absolute platform path beneath `root`, stripping the leading `/`
/// so `root` is never discarded.
pub fn under(root: &Path, abs: &str) -> PathBuf {
    root.join(abs.strip_prefix('/').unwrap_or(abs))
}

/// Read `/sys/power/pm_wakeup_irq`; a read failure falls back to `"unknown"`.
pub fn read_wakeup_irq(root: &Path) -> String {
    std::fs::read_to_string(under(root, SYS_PM_WAKEUP_IRQ))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Parse a Linux virq number from `/proc/interrupts` contents for the first
/// entry mentioning `irq_name` (e.g. `"snvs-rtc-lp"`).
pub fn parse_irq_from_proc_interrupts(contents: &str, irq_name: &str) -> Option<String> {
    for line in contents.lines() {
        let Some((irq_part, rest)) = line.split_once(':') else {
            continue;
        };
        if !rest.contains(irq_name) {
            continue;
        }
        let irq = irq_part.trim();
        if !irq.is_empty() && irq.bytes().all(|b| b.is_ascii_digit()) {
            return Some(irq.to_string());
        }
    }
    None
}

/// Look up the dynamic Linux virq number for `snvs-rtc-lp` under `root`.
pub fn lookup_rtc_wakeup_irq(root: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(under(root, PROC_INTERRUPTS)).ok()?;
    parse_irq_from_proc_interrupts(&contents, RTC_IRQ_NAME)
}

/// The on-target [`PmDevice`].
///
/// `sysroot` is `/` on the board and a temp directory in tests. `root` only
/// scopes the file operations; the halt/reboot commands are resolved beneath it
/// too, so a test can substitute a recording script for `/sbin/poweroff`
/// without root privileges.
pub struct Platform {
    sysroot: PathBuf,
}

impl Platform {
    pub fn new(sysroot: PathBuf) -> Self {
        Self { sysroot }
    }

    fn write_under(&self, abs: &str, data: &str) -> Result<(), PlatformError> {
        let path = under(&self.sysroot, abs);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PlatformError::Io(format!("create {}: {e}", parent.display())))?;
        }
        std::fs::write(&path, data)
            .map_err(|e| PlatformError::Io(format!("write {}: {e}", path.display())))
    }

    /// Write the kernel's suspend state. The write blocks until resume; a
    /// failure (unsupported state, no wakeup source, EBUSY) is reported rather
    /// than treated as a suspend that happened.
    fn suspend(&self) -> Result<Option<String>, PlatformError> {
        let path = under(&self.sysroot, SYS_POWER_STATE);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| PlatformError::Io(format!("open {}: {e}", path.display())))?;
        file.write_all(SYS_POWER_MEM.as_bytes())
            .map_err(|e| PlatformError::Io(format!("write {}: {e}", path.display())))?;
        Ok(Some(read_wakeup_irq(&self.sysroot)))
    }

    /// s6's request utility exits after notifying init, not after shutdown.
    /// Inspect that status so a refused shutdown cannot be reported as issued.
    fn power_command(&self, abs: &str) -> Result<(), PlatformError> {
        let path = under(&self.sysroot, abs);
        let mut child = Command::new(&path)
            .spawn()
            .map_err(|e| PlatformError::Io(format!("exec {}: {e}", path.display())))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match child
                .try_wait()
                .map_err(|e| PlatformError::Io(e.to_string()))?
            {
                Some(status) if status.success() => return Ok(()),
                Some(status) => {
                    return Err(PlatformError::Command(format!(
                        "{} exited {status}",
                        path.display()
                    )))
                }
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PlatformError::Command(format!(
                        "{} request timed out",
                        path.display()
                    )));
                }
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
    }
}

impl PmDevice for Platform {
    fn power(&mut self, cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
        match cmd {
            PowerCmd::Suspend => self.suspend(),
            // Both are one-way: the unit is stopping, so there is no resume to
            // wait for and no wake source to read.
            PowerCmd::PowerOff => self.power_command(CMD_POWEROFF).map(|_| None),
            PowerCmd::Reboot => self.power_command(CMD_REBOOT).map(|_| None),
        }
    }

    fn set_governor(&mut self, governor: &str) -> Result<(), PlatformError> {
        self.write_under(SYS_CPU_GOVERNOR, governor)
    }

    fn enable_wakeup(&mut self, tty: &str) -> Result<(), PlatformError> {
        self.write_under(&format!("/sys/class/tty/{tty}/power/wakeup"), TTY_WAKEUP)
    }

    fn write_marker(&mut self, path: &str) -> Result<(), PlatformError> {
        self.write_under(path, "1\n")
    }

    fn take_marker(&mut self, path: &str) -> Result<bool, PlatformError> {
        let path = under(&self.sysroot, path);
        match std::fs::metadata(&path) {
            Ok(_) => std::fs::remove_file(&path)
                .map(|_| true)
                .map_err(|e| PlatformError::Io(format!("remove {}: {e}", path.display()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(PlatformError::Io(format!("stat {}: {e}", path.display()))),
        }
    }

    fn set_rtc_wakealarm(&mut self, epoch_secs: Option<u64>) -> Result<(), PlatformError> {
        let path = under(&self.sysroot, SYS_RTC_WAKEALARM);
        let write_val = |val: &str| -> Result<(), PlatformError> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .map_err(|e| PlatformError::Io(format!("open {}: {e}", path.display())))?;
            file.write_all(val.as_bytes())
                .map_err(|e| PlatformError::Io(format!("write {}: {e}", path.display())))
        };
        // Linux rtc sysfs requires clearing any existing alarm with "0" before
        // writing a new non-zero epoch timestamp (otherwise write fails -EBUSY).
        write_val("0\n")?;
        if let Some(secs) = epoch_secs {
            write_val(&format!("{secs}\n"))?;
        }
        Ok(())
    }

    fn rtc_wakeup_irq(&self) -> Option<String> {
        lookup_rtc_wakeup_irq(&self.sysroot)
    }
}

#[cfg(test)]
#[path = "../tests/unit/platform.rs"]
mod tests;
