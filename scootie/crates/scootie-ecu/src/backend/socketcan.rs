//! The on-target CAN backend: an `AF_CAN` raw socket on the interface
//! `scootie-netcfg` brought up (the bitrate is never touched here).
//!
//! Receive and transmit are one syscall each into a stack `struct can_frame`;
//! the frame conversion is pure and tested on the host, so the socket layer is
//! only the `if_nametoindex`/`socket`/`bind`/`read`/`write` shim. Link state
//! comes from the rtnetlink reader in [`crate::backend::netlink`].

use std::ffi::CString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::unix::io::RawFd;

use crate::backend::netlink::NetlinkReader;
use crate::can::{CanDevice, Frame, LinkSample};

/// `CAN_EFF_FLAG`: 29-bit extended identifier.
const CAN_EFF_FLAG: u32 = 0x8000_0000;
/// `CAN_RTR_FLAG`: remote transmission request (no payload).
const CAN_RTR_FLAG: u32 = 0x4000_0000;
/// `CAN_ERR_FLAG`: controller error frame, not bus data.
const CAN_ERR_FLAG: u32 = 0x2000_0000;
/// `CAN_EFF_MASK` / `CAN_SFF_MASK`.
const CAN_EFF_MASK: u32 = 0x1FFF_FFFF;
const CAN_SFF_MASK: u32 = 0x0000_07FF;
/// `CAN_MAX_DLEN`.
const CAN_MAX_DLEN: usize = 8;

/// `CAN_RAW` protocol and `SOL_CAN_RAW` options (`linux/can/raw.h`); `libc`
/// exports `AF_CAN` and `CAN_RAW` is only in its private uapi module.
const CAN_RAW: libc::c_int = 1;
const SOL_CAN_RAW: libc::c_int = 101;
const CAN_RAW_LOOPBACK: libc::c_int = 3;
const CAN_RAW_RECV_OWN_MSGS: libc::c_int = 4;

/// `struct can_frame`: 16 bytes, `data` 8-byte aligned.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct RawFrame {
    can_id: u32,
    can_dlc: u8,
    _pad: u8,
    _res0: u8,
    _res1: u8,
    data: [u8; CAN_MAX_DLEN],
}

impl RawFrame {
    fn zeroed() -> RawFrame {
        // SAFETY: all-zero is a valid `can_frame` (integers and a byte array).
        unsafe { zeroed() }
    }
}

/// `struct sockaddr_can`: family, interface index, and a zeroed 16-byte
/// protocol address union (its 8-byte alignment sets the total to 24 bytes).
#[repr(C)]
struct SockaddrCan {
    can_family: libc::sa_family_t,
    can_ifindex: libc::c_int,
    can_addr: [u64; 2],
}

/// The raw-socket device for one CAN interface.
pub struct SocketCanDevice {
    fd: RawFd,
    ifname: String,
    netlink: NetlinkReader,
}

impl SocketCanDevice {
    /// Open a non-blocking `CAN_RAW` socket bound to `ifname`, with local
    /// loopback and own-message receive disabled. The bitrate is configued by
    /// `scootie-netcfg` and is not touched here.
    pub fn open(ifname: &str) -> io::Result<SocketCanDevice> {
        let name = CString::new(ifname).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("interface name {ifname:?} contains a NUL"),
            )
        })?;
        // SAFETY: `name` is a valid NUL-terminated string for the call.
        let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if ifindex == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: plain socket(2); the fd is owned by the returned device.
        let fd = unsafe {
            libc::socket(
                libc::AF_CAN,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                CAN_RAW,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Every failure below drops `dev`, closing the socket.
        let dev = SocketCanDevice {
            fd,
            ifname: ifname.to_string(),
            netlink: NetlinkReader::new(ifname),
        };

        let zero: libc::c_int = 0;
        for option in [CAN_RAW_LOOPBACK, CAN_RAW_RECV_OWN_MSGS] {
            // SAFETY: a `c_int` option value for the CAN_RAW level of our fd.
            let rc = unsafe {
                libc::setsockopt(
                    fd,
                    SOL_CAN_RAW,
                    option,
                    &zero as *const libc::c_int as *const libc::c_void,
                    size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let addr = SockaddrCan {
            can_family: libc::AF_CAN as libc::sa_family_t,
            can_ifindex: ifindex as libc::c_int,
            can_addr: [0; 2],
        };
        // SAFETY: `addr` is a fully initialised `sockaddr_can` of exactly the
        // length passed, and outlives the call.
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const SockaddrCan as *const libc::sockaddr,
                size_of::<SockaddrCan>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(dev)
    }

    /// Raw file descriptor of the non-blocking `CAN_RAW` socket for `poll(2)`.
    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Read one data frame, skipping error/RTR frames so callers can drain batches cleanly.
    /// `EAGAIN`/`EWOULDBLOCK` returns `Ok(None)` and `EINTR` retries.
    pub fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        const MAX_SKIP: usize = 256;
        let mut raw = RawFrame::zeroed();
        let mut skipped = 0usize;
        loop {
            // SAFETY: writing at most `size_of::<RawFrame>()` bytes into the
            // stack frame we own.
            let n = unsafe {
                libc::read(
                    self.fd,
                    &mut raw as *mut RawFrame as *mut libc::c_void,
                    size_of::<RawFrame>(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => return Ok(None),
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }
            if n as usize == size_of::<RawFrame>() {
                if let Some(frame) = Self::frame_from_raw(&raw) {
                    return Ok(Some(frame));
                }
            }
            skipped += 1;
            if skipped >= MAX_SKIP {
                return Ok(None);
            }
        }
    }

    pub fn write_frame(&self, frame: &Frame) -> io::Result<()> {
        let raw = Self::raw_from_frame(frame);
        loop {
            // SAFETY: reading exactly `size_of::<RawFrame>()` bytes from `raw`,
            // which lives for the call.
            let n = unsafe {
                libc::write(
                    self.fd,
                    &raw as *const RawFrame as *const libc::c_void,
                    size_of::<RawFrame>(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n as usize != size_of::<RawFrame>() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write to CAN socket",
                ));
            }
            return Ok(());
        }
    }

    /// Convert a raw kernel frame into a service frame; `None` for error and
    /// remote-request frames, which carry no controller data.
    fn frame_from_raw(raw: &RawFrame) -> Option<Frame> {
        if raw.can_id & (CAN_ERR_FLAG | CAN_RTR_FLAG) != 0 {
            return None;
        }
        let id = if raw.can_id & CAN_EFF_FLAG != 0 {
            raw.can_id & CAN_EFF_MASK
        } else {
            raw.can_id & CAN_SFF_MASK
        };
        let len = (raw.can_dlc as usize).min(CAN_MAX_DLEN);
        Some(Frame::new(id, &raw.data[..len]))
    }

    /// Convert a service frame into its wire form. The service only transmits
    /// standard 11-bit identifiers, so the payload is at most 8 bytes.
    fn raw_from_frame(frame: &Frame) -> RawFrame {
        let mut raw = RawFrame::zeroed();
        raw.can_id = frame.id & CAN_SFF_MASK;
        raw.can_dlc = frame.len.min(CAN_MAX_DLEN as u8);
        raw.data = frame.data;
        raw
    }
}

impl Drop for SocketCanDevice {
    fn drop(&mut self) {
        // SAFETY: the fd was opened by `open` and is not used after this.
        unsafe {
            libc::close(self.fd);
        }
    }
}

impl CanDevice for SocketCanDevice {
    fn recv(&mut self) -> Option<Frame> {
        match self.read_frame() {
            Ok(frame) => frame,
            Err(e) => {
                // No lifecycle owner here (the reconnect wrapper reads
                // `read_frame` directly); a bare device only reports.
                log::debug!("CAN receive on {}: {e}", self.ifname);
                None
            }
        }
    }

    fn send(&mut self, frame: &Frame) {
        if let Err(e) = self.write_frame(frame) {
            log::debug!("CAN transmit on {}: {e}", self.ifname);
        }
    }

    fn link_sample(&mut self) -> Option<LinkSample> {
        self.netlink.read_link().ok()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/backend/socketcan.rs"]
mod tests;
