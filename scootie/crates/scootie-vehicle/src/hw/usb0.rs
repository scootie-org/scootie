//! The `usb0` network interface control action.
//!
//! This module only *executes* the action; the policy that decides whether the
//! link should be up belongs to the usb0 policy. Production changes IFF_UP through
//! the kernel, so a subprocess cannot stall the physical control loop.

use std::process::Command;

use crate::device::HwError;

/// Setup operation seam. USB link flags use the native kernel operation;
/// module loading is only used during initial PWM setup.
pub trait CommandRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError>;
}

/// Production runner.
#[derive(Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<(), HwError> {
        if program == "ip" && args.len() == 4 && args[..3] == ["link", "set", "usb0"] {
            return set_link_up("usb0", args[3] == "up");
        }
        match Command::new(program).args(args).status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => {
                log::warn!("`{program} {}` exited with {status}", args.join(" "));
                Err(HwError::LineFailed)
            }
            Err(e) => {
                log::warn!("cannot run `{program} {}`: {e}", args.join(" "));
                Err(HwError::LineFailed)
            }
        }
    }
}

/// libc owns the native ifreq layout; do not duplicate another kernel ABI.
fn set_link_up(name: &str, enabled: bool) -> Result<(), HwError> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    if name.len() >= libc::IFNAMSIZ {
        return Err(HwError::UnknownChannel);
    }
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(HwError::LineFailed);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *dst = src as libc::c_char;
    }
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCGIFFLAGS, &mut req) } < 0 {
        return Err(HwError::LineFailed);
    }
    let old = unsafe { req.ifr_ifru.ifru_flags };
    let flags = if enabled {
        old | libc::IFF_UP as i16
    } else {
        old & !(libc::IFF_UP as i16)
    };
    if flags == old {
        return Ok(());
    }
    req.ifr_ifru.ifru_flags = flags;
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCSIFFLAGS, &req) } < 0 {
        return Err(HwError::LineFailed);
    }
    Ok(())
}

/// `ip link set usb0 up|down`; a non-zero exit or a failed spawn is
/// `LineFailed`.
pub fn set_usb0(runner: &mut dyn CommandRunner, enabled: bool) -> Result<(), HwError> {
    let action = if enabled { "up" } else { "down" };
    runner
        .run("ip", &["link", "set", "usb0", action])
        .inspect_err(|_| log::warn!("ip link set usb0 {action} failed"))
}

#[cfg(test)]
#[path = "../../tests/unit/hw/usb0.rs"]
mod tests;
