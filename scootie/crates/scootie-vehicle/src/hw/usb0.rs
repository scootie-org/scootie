//! The `usb0` network interface control action.
//!
//! This module only *executes* the action; the policy that decides whether the
//! link should be up belongs to the usb0 policy. Production changes `IFF_UP`
//! directly through `SIOCGIFFLAGS` / `SIOCSIFFLAGS` ioctls, so no subprocess
//! can stall the physical control loop.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::device::HwError;

/// Seam for toggling the `usb0` network interface's administrative up/down
/// flag. Production drives `SIOCGIFFLAGS`/`SIOCSIFFLAGS` directly via
/// [`SystemUsb0Link`]; tests inject a mock.
pub trait Usb0Link {
    fn set_up(&self, up: bool) -> io::Result<()>;
}

/// Production `usb0` link controller backed by kernel ioctls.
#[derive(Default)]
pub struct SystemUsb0Link;

impl Usb0Link for SystemUsb0Link {
    fn set_up(&self, up: bool) -> io::Result<()> {
        set_link_up("usb0", up)
    }
}

/// libc owns the native ifreq layout; do not duplicate another kernel ABI.
fn set_link_up(name: &str, enabled: bool) -> io::Result<()> {
    if name.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interface name exceeds IFNAMSIZ",
        ));
    }
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *dst = src as libc::c_char;
    }
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCGIFFLAGS, &mut req) } < 0 {
        return Err(io::Error::last_os_error());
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
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Set the `usb0` interface up or down; any I/O failure maps to
/// [`HwError::LineFailed`].
pub fn set_usb0(link: &dyn Usb0Link, enabled: bool) -> Result<(), HwError> {
    let action = if enabled { "up" } else { "down" };
    link.set_up(enabled).map_err(|e| {
        log::warn!("usb0 link set {action} failed: {e}");
        HwError::LineFailed
    })
}

#[cfg(test)]
#[path = "../../tests/unit/hw/usb0.rs"]
mod tests;
