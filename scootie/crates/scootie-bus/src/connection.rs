//! Bounded Unix socket connect and readiness, without another runtime/thread.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::client::BusError;

pub(crate) fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid broker socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (out, b) in address.sun_path.iter_mut().zip(bytes) {
        *out = *b as _;
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let rc = unsafe {
        libc::connect(
            fd,
            &address as *const _ as *const libc::sockaddr,
            std::mem::size_of_val(&address) as _,
        )
    };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
        if !wait(&stream, libc::POLLOUT, timeout)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "broker connect timed out",
            ));
        }
        if let Some(e) = stream.take_error()? {
            return Err(e);
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(crate) fn wait_readable(stream: &UnixStream, timeout: Duration) -> Result<(), BusError> {
    match wait(stream, libc::POLLIN, timeout) {
        Ok(true) => Ok(()),
        Ok(false) => Err(BusError::Idle),
        Err(err) => Err(BusError::from_io(err)),
    }
}

/// Wait indefinitely until `stream` becomes readable (or EOF/HUP), retrying
/// cleanly on `EINTR`.
pub(crate) fn wait_readable_indefinite(stream: &UnixStream) -> Result<(), BusError> {
    loop {
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc > 0 {
            return Ok(());
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BusError::from_io(err));
        }
    }
}

/// Wait indefinitely until `stream` becomes readable (or EOF/HUP) or `stop_fd`
/// becomes readable.
///
/// Returns `Ok(false)` immediately when `stop_fd` is signaled, `Ok(true)` when
/// `stream` is ready for reading, or `Err` on a poll failure.
pub(crate) fn wait_readable_or_stop(stream: &UnixStream, stop_fd: RawFd) -> Result<bool, BusError> {
    loop {
        let mut pfds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pfds` is a valid array of 2 `pollfd` structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(BusError::from_io(err));
        }
        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
        {
            return Ok(false);
        }
        if pfds[0].revents != 0 {
            return Ok(true);
        }
    }
}

/// Non-blocking readiness check (`poll(fd, POLLIN, 0)`): returns `Ok(true)`
/// when the socket has unread bytes or EOF/HUP ready for `read`, `Ok(false)`
/// when nothing is pending.
pub(crate) fn is_readable(stream: &UnixStream) -> io::Result<bool> {
    loop {
        let mut fd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` points to a valid `pollfd` for 1 descriptor.
        let rc = unsafe { libc::poll(&mut fd, 1, 0) };
        if rc == 0 {
            return Ok(false);
        }
        if rc > 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Wait up to `timeout` for `events` on `stream`.
///
/// Returns `Ok(true)` when ready (EOF/HUP is decoded by the subsequent read),
/// `Ok(false)` when `timeout` elapses, or `Err` on a poll failure.
fn wait(stream: &UnixStream, events: i16, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        let mut fd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        let timeout_ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: `fd` points to a valid `pollfd` for 1 descriptor.
        let rc = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// Total length of a standard Cap'n Proto stream frame once its segment table
/// is present. Retaining bytes until this length is available lets a hardware
/// scheduling slice end without losing a partially read frame.
pub(crate) fn frame_size(bytes: &[u8]) -> Result<Option<usize>, BusError> {
    if bytes.len() < 8 {
        return Ok(None);
    }
    let Some((head, _)) = bytes.split_first_chunk::<4>() else {
        return Ok(None);
    };
    let count = u32::from_le_bytes(*head) as u64 + 1;
    if count >= 512 {
        return Err(BusError::Protocol("invalid broker segment count".into()));
    }
    let table = ((count as usize + 2) & !1) * 4;
    if bytes.len() < table {
        return Ok(None);
    }
    let mut size = table;
    for entry in bytes[4..4 + count as usize * 4].as_chunks::<4>().0 {
        let words = u32::from_le_bytes(*entry) as u64;
        let next = size as u64 + words * 8;
        // Broker's outbound queue has the same 8MiB ceiling.
        if next > 8 * 1024 * 1024 {
            return Err(BusError::Protocol("broker frame exceeds 8MiB".into()));
        }
        size = next as usize;
    }
    Ok(Some(size))
}

#[cfg(test)]
#[path = "../tests/unit/connection_frame_tests.rs"]
mod frame_tests;
